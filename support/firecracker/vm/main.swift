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
    let kernel, initrd, mac: String
    let disks: [Disk]
    let cpus: Int
    let memoryMib: UInt64
    let hostToGuest, guestToHost: [Forward]
}

guard CommandLine.arguments.count == 2,
    let options = try? JSONDecoder().decode(Options.self, from: Data(CommandLine.arguments[1].utf8))
else { fail("expected one JSON options argument") }

let stopPort: UInt32 = 1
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
        guard let host = openSocket(endpoint, { connect($0, $1, $2) }) else {
            print("firecracker-vm: nothing is listening on \(endpoint)")
            return false
        }
        bridge(host, connection)
        return true
    }
}

func connectWhenReady(_ guest: VZVirtioSocketDevice, _ port: UInt32, _ host: Int32) {
    nonisolated(unsafe) let guest = guest
    guest.connect(toPort: port) { result in
        switch result {
        case .success(let connection): bridge(host, connection)
        case .failure:
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { connectWhenReady(guest, port, host) }
        }
    }
}

final class Lifecycle: NSObject, VZVirtualMachineDelegate {
    var stopping = false
    func guestDidStop(_ machine: VZVirtualMachine) {
        if stopping { exit(0) }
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
boot.commandLine = "console=hvc0 root=/dev/vda rootfstype=squashfs ro init=/sbin/firecracker-vm-init panic=-1 net.ifnames=0 quiet"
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
    for (server, port) in servers {
        Thread.detachNewThread {
            while true {
                let host = accept(server, nil, nil)
                guard host >= 0 else { continue }
                DispatchQueue.main.async { connectWhenReady(guest, port, host) }
            }
        }
    }
}

let signals = [SIGTERM, SIGINT].map { number in
    signal(number, SIG_IGN)
    let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
    source.setEventHandler {
        guard !lifecycle.stopping else { return }
        lifecycle.stopping = true
        guest.connect(toPort: stopPort) { result in
            if case .failure = result { exit(0) }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 4) {
            print("firecracker-vm: the VM did not stop in time; powering it off")
            exit(0)
        }
    }
    source.resume()
    return source
}
withExtendedLifetime((signals, hostServices)) { RunLoop.main.run() }
