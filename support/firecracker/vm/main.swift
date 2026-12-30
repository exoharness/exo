import Foundation
@preconcurrency import Virtualization

setbuf(stdout, nil)
signal(SIGPIPE, SIG_IGN)

func fail(_ message: String) -> Never {
    print("firecracker-vm: \(message)")
    exit(1)
}

enum Endpoint: Decodable {
    case unix(path: String)
    case tcp(port: UInt16)
}

struct Forward: Decodable {
    let host: Endpoint
    let vsockPort: UInt32
}

struct Disk: Decodable {
    let path: String
    let readOnly: Bool
}

struct Options: Decodable {
    let kernel, initrd, mac, arguments: String
    let disks: [Disk]
    let cpus: Int
    let memoryMib: UInt64
    let hostToGuest, guestToHost: [Forward]
}

guard CommandLine.arguments.count == 2,
    let options = try? JSONDecoder().decode(Options.self, from: Data(CommandLine.arguments[1].utf8))
else { fail("expected one JSON options argument") }

let stopPort: UInt32 = 1
let healthPort: UInt32 = 4
let connectSeconds = 5.0
let healthSeconds = 10.0
let healthFailures = 3
let startSeconds = 120.0
var files = rlimit(rlim_cur: 10240, rlim_max: 10240)
setrlimit(RLIMIT_NOFILE, &files)

func openSocket(
    _ endpoint: Endpoint, _ call: (Int32, UnsafePointer<sockaddr>, socklen_t) -> Int32
) -> Int32? {
    let fd: Int32
    let status: Int32
    switch endpoint {
    case .tcp(let port):
        fd = socket(AF_INET, SOCK_STREAM, 0)
        var reuse: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        status = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                call(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
    case .unix(let path):
        fd = socket(AF_UNIX, SOCK_STREAM, 0)
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        guard path.utf8.count < MemoryLayout.size(ofValue: address.sun_path) else {
            fail("socket path is too long: \(path)")
        }
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: path.utf8) }
        status = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                call(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
    }
    guard status == 0 else {
        close(fd)
        return nil
    }
    return fd
}

func listen(on endpoint: Endpoint) -> Int32 {
    if case .unix(let path) = endpoint { unlink(path) }
    guard let server = openSocket(endpoint, { bind($0, $1, $2) }), listen(server, 128) == 0 else {
        fail("could not listen on \(endpoint): \(String(cString: strerror(errno)))")
    }
    return server
}

func copy(from source: Int32, to destination: Int32) {
    var buffer = [UInt8](repeating: 0, count: 64 * 1024)
    while true {
        let count = read(source, &buffer, buffer.count)
        if count < 0 && errno == EINTR { continue }
        if count <= 0 { break }
        var sent = 0
        while sent < count {
            let written = buffer.withUnsafeBytes { write(destination, $0.baseAddress! + sent, count - sent) }
            if written < 0 && errno == EINTR { continue }
            if written <= 0 {
                shutdown(source, SHUT_RD)
                return
            }
            sent += written
        }
    }
    shutdown(destination, SHUT_WR)
}

@Sendable func bridge(_ host: Int32, _ guest: VZVirtioSocketConnection) {
    for fd in [host, guest.fileDescriptor] {
        _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) & ~O_NONBLOCK)
    }
    let group = DispatchGroup()
    for (source, destination) in [(host, guest.fileDescriptor), (guest.fileDescriptor, host)] {
        group.enter()
        Thread.detachNewThread {
            copy(from: source, to: destination)
            group.leave()
        }
    }
    group.notify(queue: .main) {
        close(host)
        guest.close()
    }
}

final class HostService: NSObject, VZVirtioSocketListenerDelegate {
    let endpoint: Endpoint
    init(_ endpoint: Endpoint) { self.endpoint = endpoint }
    func listener(
        _ listener: VZVirtioSocketListener, shouldAcceptNewConnection connection: VZVirtioSocketConnection,
        from device: VZVirtioSocketDevice
    ) -> Bool {
        let endpoint = endpoint
        nonisolated(unsafe) let connection = connection
        // A stalled host service must not block the main queue.
        Thread.detachNewThread {
            let host = openSocket(endpoint, { connect($0, $1, $2) })
            DispatchQueue.main.async {
                if let host {
                    bridge(host, connection)
                } else {
                    print("firecracker-vm: nothing is listening on \(endpoint)")
                    connection.close()
                }
            }
        }
        return true
    }
}

/// Connects one accepted host socket to the guest. It waits while the VM starts, then for connectSeconds.
final class PendingConnection: @unchecked Sendable {
    let host: Int32
    let port: UInt32
    var finished = false

    init(_ host: Int32, port: UInt32) {
        self.host = host
        self.port = port
        attempt()
        expire()
    }

    func attempt() {
        guest.connect(toPort: port) { [self] result in
            switch result {
            case .success(let connection):
                if finished { return connection.close() }
                finished = true
                bridge(host, connection)
            case .failure:
                if finished { return }
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { [self] in
                    if !finished { attempt() }
                }
            }
        }
    }

    func expire() {
        DispatchQueue.main.asyncAfter(deadline: .now() + connectSeconds) { [self] in
            if finished { return }
            if !health.ready { return expire() }
            finished = true
            print("firecracker-vm: nothing accepted a connection on VM port \(port)")
            close(host)
        }
    }
}

final class Health: @unchecked Sendable {
    var ready = false
    var failures = 0
    let started = DispatchTime.now()

    func check() {
        var answered = false
        let finish = { [self] (healthy: Bool) in
            if answered || lifecycle.stopping { return }
            answered = true
            if healthy {
                ready = true
                failures = 0
            } else if ready {
                failures += 1
                if failures == healthFailures { return stop("the VM's service stopped responding") }
            } else if DispatchTime.now() > started + startSeconds {
                return stop("the VM's service was not healthy within \(Int(startSeconds)) seconds")
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + (ready ? 5 : 0.2)) { [self] in check() }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + healthSeconds) { finish(false) }
        guest.connect(toPort: healthPort) { result in
            guard case .success(let reply) = result else { return finish(false) }
            nonisolated(unsafe) let connection = reply
            let descriptor = connection.fileDescriptor
            Thread.detachNewThread {
                var event = pollfd(fd: descriptor, events: Int16(POLLIN), revents: 0)
                var byte: UInt8 = 0
                let healthy = poll(&event, 1, Int32(healthSeconds * 1000)) == 1 && read(descriptor, &byte, 1) == 1
                DispatchQueue.main.async {
                    connection.close()
                    finish(healthy)
                }
            }
        }
    }
}

/// Stops the guest cleanly, then exits. With a reason, reports it and exits with an error.
func stop(_ reason: String? = nil) {
    guard !lifecycle.stopping else { return }
    lifecycle.stopping = true
    if let reason {
        print("firecracker-vm: \(reason)")
        lifecycle.status = 1
    }
    guest.connect(toPort: stopPort) { result in
        if case .failure = result { exit(lifecycle.status) }
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 4) {
        print("firecracker-vm: the VM did not stop in time; powering it off")
        exit(lifecycle.status)
    }
}

final class Lifecycle: NSObject, VZVirtualMachineDelegate {
    var stopping = false
    var status: Int32 = 0
    func guestDidStop(_ machine: VZVirtualMachine) {
        if stopping { exit(status) }
        fail("the VM stopped unexpectedly")
    }
    func virtualMachine(_ machine: VZVirtualMachine, didStopWithError error: Error) {
        fail("the VM crashed: \(error as NSError)")
    }
}

guard VZGenericPlatformConfiguration.isNestedVirtualizationSupported else {
    fail("running Firecracker requires an M3 or newer Mac")
}
let configuration = VZVirtualMachineConfiguration()
let platform = VZGenericPlatformConfiguration()
platform.isNestedVirtualizationEnabled = true
configuration.platform = platform
let boot = VZLinuxBootLoader(kernelURL: URL(fileURLWithPath: options.kernel))
boot.initialRamdiskURL = URL(fileURLWithPath: options.initrd)
boot.commandLine = "console=hvc0 root=/dev/vda rootfstype=squashfs ro init=/sbin/firecracker-vm-init panic=-1 net.ifnames=0 quiet \(options.arguments)"
configuration.bootLoader = boot
configuration.cpuCount = min(options.cpus, VZVirtualMachineConfiguration.maximumAllowedCPUCount)
configuration.memorySize = options.memoryMib << 20
let network = VZVirtioNetworkDeviceConfiguration()
network.attachment = VZNATNetworkDeviceAttachment()
guard let mac = VZMACAddress(string: options.mac) else { fail("invalid MAC address \(options.mac)") }
network.macAddress = mac
configuration.networkDevices = [network]
configuration.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
configuration.socketDevices = [VZVirtioSocketDeviceConfiguration()]
let console = VZVirtioConsoleDeviceSerialPortConfiguration()
console.attachment = VZFileHandleSerialPortAttachment(
    fileHandleForReading: nil, fileHandleForWriting: FileHandle.standardOutput)
configuration.serialPorts = [console]
do {
    configuration.storageDevices = try options.disks.map {
        VZVirtioBlockDeviceConfiguration(
            attachment: try VZDiskImageStorageDeviceAttachment(
                url: URL(fileURLWithPath: $0.path), readOnly: $0.readOnly))
    }
    try configuration.validate()
} catch { fail("invalid VM configuration: \(error)") }

let machine = VZVirtualMachine(configuration: configuration)
let lifecycle = Lifecycle()
machine.delegate = lifecycle
let guest = machine.socketDevices[0] as! VZVirtioSocketDevice
let health = Health()
let hostServices = options.guestToHost.map { forward in
    let service = HostService(forward.host)
    let listener = VZVirtioSocketListener()
    listener.delegate = service
    guest.setSocketListener(listener, forPort: forward.vsockPort)
    return service
}
let servers = options.hostToGuest.map { (listen(on: $0.host), $0.vsockPort) }

machine.start { result in
    if case .failure(let error) = result { fail("could not start the VM: \(error as NSError)") }
    health.check()
    for (server, port) in servers {
        Thread.detachNewThread {
            while true {
                let host = accept(server, nil, nil)
                guard host >= 0 else {
                    usleep(100_000)
                    continue
                }
                DispatchQueue.main.async { _ = PendingConnection(host, port: port) }
            }
        }
    }
}

let signals = [SIGTERM, SIGINT].map { number in
    signal(number, SIG_IGN)
    let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
    source.setEventHandler { stop() }
    source.resume()
    return source
}
withExtendedLifetime((signals, hostServices)) { RunLoop.main.run() }
