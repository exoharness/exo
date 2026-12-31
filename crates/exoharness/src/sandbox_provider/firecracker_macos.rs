//! The parts of the Firecracker backend that Linux does with root, namespaces, cgroups and
//! nftables, for Firecracker's port to macOS. Each function here replaces the one of the same name.
//!
//! A sandbox belongs to the user who runs Exo, and is one process that uses Apple's
//! Hypervisor.framework. The port keeps the network inside of that process: it reads the
//! addresses and the nftables rules from the file `tap0`, and takes changes at `tap0.sock`.

use std::os::unix::process::CommandExt;

use super::*;

/// Files keep the user who runs Exo as their owner, as there are no other users involved.
pub(super) fn chown(_path: impl AsRef<Path>, _uid: Option<u32>, _gid: Option<u32>) -> Result<()> {
    Ok(())
}

/// The user who has to own what the host runs and trusts.
pub(in crate::sandbox_provider) fn trusted_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

pub(super) fn is_trusted(metadata: &fs::Metadata) -> bool {
    // Homebrew's directories are writable for the group of administrators.
    metadata.uid() == 0 || metadata.uid() == trusted_uid()
}

/// A short path to the state root. Paths of sockets can have at most 104 bytes on macOS, which is
/// too few for one below most home directories.
pub(super) fn short_state_root(state_root: &Path) -> Result<PathBuf> {
    let digest = format!("{:x}", Sha256::digest(state_root.as_os_str().as_bytes()));
    let short = PathBuf::from(format!("/tmp/exo-{}", &digest[..12]));
    match std::os::unix::fs::symlink(state_root, &short) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error.into()),
        _ => {}
    }
    // Anyone can write to this directory, but only the owner can change what is in it.
    ensure!(
        fs::symlink_metadata(&short)?.uid() == trusted_uid()
            && fs::read_link(&short)? == state_root,
        "{} is not a link to the Firecracker state root",
        short.display()
    );
    Ok(short)
}

pub(super) fn validate_host() -> Result<()> {
    // Everything else fails when it is used.
    trusted_host_command("mkfs.ext4")
        .context("Firecracker requires mkfs.ext4; install it with `brew install e2fsprogs`")?;
    Ok(())
}

pub(super) fn host_growth_capacity(
    config: &FirecrackerConfig,
) -> Result<FirecrackerGrowthCapacity> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize", "hw.logicalcpu"])
        .output()?;
    let output = String::from_utf8(output.stdout)?;
    let mut values = output.lines().map(str::parse::<u64>);
    let mut value = || {
        values
            .next()
            .context("sysctl has too few values")?
            .map_err(anyhow::Error::from)
    };
    let (bytes, cpus) = (value()?, value()?);
    let memory_mib = (bytes >> 20) * 100 / (100 + u64::from(config.memory_overhead_percent));
    let resources =
        SandboxResourceShape::new(u8::try_from(cpus.min(32))?, u32::try_from(memory_mib)?)
            .context("sandbox allocation capacity is empty")?;
    Ok(FirecrackerGrowthCapacity {
        resources,
        memory_slot_size_mib: resources
            .memory_mib
            .get()
            .div_ceil(500)
            .next_power_of_two()
            .max(128),
    })
}

/// Copies share their blocks until one of them is written, as reflinks do.
pub(super) fn copy_sparse_with_mode(
    source: &Path,
    destination: &Path,
    _mode: SparseCopyMode,
) -> Result<()> {
    if destination.try_exists()? {
        fs::remove_file(destination)?;
    }
    let (from, to) = (
        std::ffi::CString::new(source.as_os_str().as_bytes())?,
        std::ffi::CString::new(destination.as_os_str().as_bytes())?,
    );
    // SAFETY: both are valid strings.
    if unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("cloning {} to {}", source.display(), destination.display()));
    }
    // Unlike `cp`, a clone has the mode of its source, which can be read-only.
    fs::set_permissions(destination, Permissions::from_mode(0o600))?;
    Ok(())
}

fn network_dir(state_root: &Path, network: &NetworkConfig) -> PathBuf {
    state_root.join("networks").join(&network.nft_table)
}

#[derive(Serialize, Deserialize)]
struct Device {
    gateway: Ipv4Addr,
    guest: Ipv4Addr,
    host: Ipv4Addr,
    interface: String,
    rules: String,
}

pub(super) fn prepare_network(
    config: &FirecrackerConfig,
    network: &NetworkConfig,
    policy: &crate::EgressPolicy,
    egress_proxy: Option<crate::SandboxEgressProxy>,
    _jailer_uid: u32,
) -> Result<()> {
    let directory = network_dir(&config.state_root, network);
    cleanup_network_blocking(&config.state_root, network);
    fs::create_dir_all(&directory)?;
    let device = Device {
        gateway: network.guest_gateway,
        guest: network.guest_ip,
        host: network.transit_host,
        interface: network.host_veth.clone(),
        rules: network_firewall_rules(config, network, policy, egress_proxy)?,
    };
    fs::write(directory.join("tap0"), serde_json::to_vec(&device)?)?;
    Ok(())
}

pub(super) fn cleanup_network_blocking(state_root: &Path, network: &NetworkConfig) {
    if let Err(error) = remove_directory_if_present(&network_dir(state_root, network)) {
        tracing::warn!(%error, "removing Firecracker network failed");
    }
}

pub(super) fn apply_firewall(
    state_root: &Path,
    network: &NetworkConfig,
    rules: &str,
) -> Result<()> {
    let directory = network_dir(state_root, network);
    let update = || -> Result<bool> {
        let mut stream = match StdUnixStream::connect(directory.join("tap0.sock")) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_read_timeout(Some(FIRECRACKER_API_TIMEOUT))?;
        stream.write_all(format!("nft\n{rules}").as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        ensure!(answer == "ok\n", "changing firewall rules failed: {answer}");
        Ok(true)
    };
    if update()? {
        return Ok(());
    }
    // Firecracker has not started yet, and reads the rules after it opened the socket.
    let path = directory.join("tap0");
    let mut device: Device = serde_json::from_slice(&fs::read(&path)?)?;
    device.rules.push_str(rules);
    device.rules.push('\n');
    let temporary = directory.join("tap0.new");
    fs::write(&temporary, serde_json::to_vec(&device)?)?;
    fs::rename(temporary, path)?;
    update().map(drop)
}

pub(super) async fn connect_guest_tcp(
    state_root: &Path,
    network: &NetworkConfig,
    port: u16,
) -> Result<BoxSandboxTcpStream> {
    let mut stream =
        UnixStream::connect(network_dir(state_root, network).join("tap0.sock")).await?;
    stream
        .write_all(format!("connect {port}\n").as_bytes())
        .await?;
    let mut answer = [0; 3];
    stream.read_exact(&mut answer).await?;
    ensure!(
        &answer == b"ok\n",
        "connecting to port {port} of the guest failed"
    );
    Ok(Box::pin(stream))
}

/// Starts Firecracker in the directory that would be the root of its jail.
/// What Seatbelt allows Firecracker to do, in place of the jailer and seccomp: use the hypervisor,
/// and the files of its own jail. The guest's rules decide what its network may reach.
fn seatbelt_profile(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    jail_root: &Path,
) -> Result<String> {
    let quoted = |path: &Path| -> Result<String> {
        // Seatbelt checks paths without links.
        let path = fs::canonicalize(path)?;
        let path = path.to_str().context("path is not UTF-8")?;
        Ok(serde_json::to_string(path)?)
    };
    let jail = quoted(jail_root)?;
    let inside = |name: &str| -> Result<String> {
        let path = fs::canonicalize(jail_root)?.join(name);
        Ok(serde_json::to_string(
            path.to_str().context("path is not UTF-8")?,
        )?)
    };
    let mut profile = format!(
        r#"(version 1)
(deny default)
(import "dyld-support.sb")
(allow process-exec (literal {binary}))
(allow file-read* (literal {binary}))
(allow file-read-metadata)
(allow sysctl-read)
(allow ipc-posix-shm)
(allow file-read* file-write* (subpath {jail}))
(deny file-write*
    (literal {rootfs}) (literal {kernel}) (literal {initramfs}) (subpath {snapshot}))
(allow network-bind network-inbound (local unix-socket (subpath {jail})))
(allow network-outbound (remote unix-socket (subpath {jail})))
"#,
        binary = quoted(&config.firecracker_bin)?,
        // Other sandboxes have links to the same files.
        rootfs = inside("rootfs.ext4")?,
        kernel = inside("vmlinux")?,
        initramfs = inside("initramfs.cpio")?,
        snapshot = inside("snapshot")?,
    );
    if record.network_enabled {
        let network = quoted(&network_dir(&config.state_root, &record.network()))?;
        writeln!(
            profile,
            r#"(allow file-read* file-write* (subpath {network}))
(allow network-bind network-inbound (local unix-socket (subpath {network})))
(allow network-bind (local ip))
(allow network-outbound (remote ip))"#
        )?;
    }
    Ok(profile)
}

pub(super) fn spawn_jailed_firecracker(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    jail_root: &Path,
    firecracker_arguments: &[&str],
) -> Result<()> {
    let device = jail_root.join("tap0");
    if fs::symlink_metadata(&device).is_ok() {
        fs::remove_file(&device)?;
    }
    if record.network_enabled {
        let network = network_dir(&config.state_root, &record.network());
        std::os::unix::fs::symlink(std::path::absolute(network)?.join("tap0"), device)?;
    }
    let log = File::create(jail_root.join("firecracker.stderr"))?;
    let mut child = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &seatbelt_profile(config, record, jail_root)?])
        .arg(fs::canonicalize(&config.firecracker_bin)?)
        .args(["--id", &record.machine_id, "--api-sock", JAILED_API_SOCKET])
        .args(firecracker_arguments)
        .current_dir(jail_root)
        // Like the jailer, keep signals to Exo's process group from it.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("launching Firecracker")?;
    fs::write(jail_root.join("firecracker.pid"), child.id().to_string())?;
    let machine_id = record.machine_id.clone();
    std::thread::spawn(move || match child.wait() {
        // Exo stops it with a signal.
        Ok(status) if status.code().is_some_and(|code| code != 0) => {
            tracing::warn!(machine_id, %status, "Firecracker process exited unsuccessfully");
        }
        Err(error) => {
            tracing::warn!(machine_id, %error, "failed waiting for Firecracker process");
        }
        _ => {}
    });
    Ok(())
}

fn read_pid(pid_path: &Path) -> Result<Option<rustix::process::Pid>> {
    let pid = match fs::read_to_string(pid_path) {
        Ok(pid) => pid,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("reading Firecracker pid"),
    };
    rustix::process::Pid::from_raw(pid.trim().parse().context("invalid Firecracker pid")?)
        .context("invalid Firecracker pid")
        .map(Some)
}

fn is_running(pid: rustix::process::Pid) -> bool {
    rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH)
}

pub(super) fn process_running(pid_path: &Path) -> bool {
    matches!(read_pid(pid_path), Ok(Some(pid)) if is_running(pid))
}

pub(super) fn observe_machine_process(pid_path: &Path) -> Result<Option<bool>> {
    Ok(Some(read_pid(pid_path)?.is_some_and(is_running)))
}

pub(super) fn stop_machine_process_blocking(
    machine_id: &str,
    pid_path: &Path,
    _cgroup: &Path,
    timeout: Duration,
) -> Result<()> {
    let started = Instant::now();
    let Some(pid) = read_pid(pid_path)?.filter(|pid| is_running(*pid)) else {
        return Ok(());
    };
    let command = Command::new("/bin/ps")
        .args([
            "-ww",
            "-o",
            "command=",
            "-p",
            &pid.as_raw_nonzero().to_string(),
        ])
        .output()?;
    let command = String::from_utf8_lossy(&command.stdout).into_owned();
    if !is_running(pid) {
        return Ok(());
    }
    if !command.contains(&format!("--id {machine_id} ")) {
        bail!("refusing to stop pid {pid:?}: it does not match Firecracker machine {machine_id}");
    }
    match rustix::process::kill_process(pid, rustix::process::Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(error) => return Err(error).context("signaling Firecracker process"),
    }
    while is_running(pid) {
        ensure!(
            started.elapsed() < timeout,
            "Firecracker process {pid:?} remained after SIGKILL"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// A case-sensitive filesystem to unpack an image into, which the disks of most Macs are not.
pub(in crate::sandbox_provider) struct BuildVolume(PathBuf);

impl BuildVolume {
    pub(in crate::sandbox_provider) fn new(directory: &Path, image_size_gib: u64) -> Result<Self> {
        let volume = Self(directory.join("volume"));
        fs::create_dir(&volume.0)?;
        // Layers can have twice the size of the image until later ones delete files.
        crate::local_volume::create_sized_volume(&volume.0, (image_size_gib * 3) << 30)?;
        crate::local_volume::mount_volume(&volume.0)?;
        Ok(volume)
    }

    pub(in crate::sandbox_provider) fn rootfs(&self) -> PathBuf {
        self.0.join("mount/rootfs")
    }

    pub(in crate::sandbox_provider) fn remove(self) -> Result<()> {
        crate::local_volume::unmount_volume(&self.0)?;
        fs::remove_dir_all(&self.0)?;
        Ok(())
    }
}

impl Drop for BuildVolume {
    fn drop(&mut self) {
        if let Err(error) = crate::local_volume::unmount_volume(&self.0) {
            tracing::warn!(%error, "failed to unmount the volume of an image build");
        }
    }
}

/// Lets this user set attributes on a read-only file. The mode has to stay as it is, because other
/// sandboxes check at any time that the images they share are read-only.
pub(in crate::sandbox_provider) fn allow_attributes(file: &File) -> Result<()> {
    let path = rustix::fs::getpath(file)?;
    let user = Command::new("/usr/bin/id").arg("-un").output()?;
    ensure!(user.status.success(), "finding the user's name failed");
    let rule = format!(
        "user:{} allow writeextattr",
        std::str::from_utf8(&user.stdout)?.trim()
    );
    let output = Command::new("/bin/chmod")
        .args(["+a", &rule])
        .arg(std::ffi::OsStr::from_bytes(path.as_bytes()))
        .output()?;
    ensure!(
        output.status.success(),
        "allowing attributes on {path:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

const OWNER_XATTR: &str = "dev.exo.owner";

/// Remembers the owner and mode that a file has to get in the image. An attribute stays with the
/// file through renames, hard links and deletions.
pub(in crate::sandbox_provider) fn record_owner(
    path: &Path,
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_symlink() {
        // `mkfs.ext4` runs as this user and has to read everything.
        let access = if metadata.is_dir() { 0o700 } else { 0o600 };
        fs::set_permissions(
            path,
            Permissions::from_mode(metadata.mode() & 0o777 | access),
        )?;
    }
    rustix::fs::lsetxattr(
        path,
        OWNER_XATTR,
        format!("{uid} {gid} {:o}", mode & 0o7777).as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )
    .with_context(|| format!("recording the owner of {}", path.display()))
}

/// Gives the files in an image the recorded owners and modes, and all others to `owner`.
pub(crate) fn set_image_owners(rootfs: &Path, image: &Path, owner: u32) -> Result<()> {
    let mut script = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![rootfs.to_owned()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
        if !seen.insert(metadata.ino()) {
            continue;
        }
        let mut value = [0; 64];
        let (uid, gid, mode) = match rustix::fs::lgetxattr(&path, OWNER_XATTR, &mut value) {
            Ok(length) => {
                let value = std::str::from_utf8(&value[..length])?;
                let mut fields = value.split(' ');
                let mut field = || fields.next().context("invalid recorded owner");
                (
                    field()?.parse()?,
                    field()?.parse()?,
                    u32::from_str_radix(field()?, 8)?,
                )
            }
            Err(rustix::io::Errno::NOATTR) => (owner, owner, metadata.mode() & 0o7777),
            Err(error) => return Err(error.into()),
        };
        let kind = metadata.mode() & 0o170000;
        let mode = if metadata.is_symlink() { 0o777 } else { mode };
        let name = path.strip_prefix(rootfs)?.as_os_str().as_bytes();
        ensure!(
            !name.contains(&b'\n'),
            "image has a file with a line break in its name: {}",
            path.display()
        );
        let mut quoted = b"\"/".to_vec();
        for byte in name {
            quoted.push(*byte);
            if *byte == b'"' {
                quoted.push(b'"');
            }
        }
        quoted.push(b'"');
        for (field, value) in [
            ("uid", uid.to_string()),
            ("gid", gid.to_string()),
            ("mode", format!("0{:o}", kind | mode)),
        ] {
            script.extend_from_slice(b"set_inode_field ");
            script.extend_from_slice(&quoted);
            script.extend_from_slice(format!(" {field} {value}\n").as_bytes());
        }
    }
    let mut commands = tempfile::NamedTempFile::new()?;
    commands.write_all(&script)?;
    let output = Command::new(trusted_host_command("debugfs")?)
        .args(["-w", "-f"])
        .arg(commands.path())
        .arg(image)
        .output()?;
    // It exits successfully when a command fails, and prints the version and the commands.
    let errors = String::from_utf8_lossy(&output.stderr);
    let errors = errors.lines().skip(1).collect::<Vec<_>>();
    ensure!(
        output.status.success() && errors.is_empty(),
        "debugfs failed to set the owners of an image: {}",
        errors.join("\n")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_confines_a_process_to_its_jail() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let jail = directory.path().join("jail");
        fs::create_dir(&jail)?;
        let outside = directory.path().join("outside");
        for file in [&outside, &jail.join("own"), &jail.join("rootfs.ext4")] {
            fs::write(file, "content\n")?;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")?;
        let connect = format!("exec 3<>/dev/tcp/127.0.0.1/{}", port.local_addr()?.port());
        let config = FirecrackerConfig {
            state_root: directory.path().into(),
            firecracker_bin: "/bin/bash".into(),
            ..Default::default()
        };
        let mut record = MachineRecord {
            machine_id: "fc-seatbelt".into(),
            spec_hash: "test".into(),
            runtime: super::super::tests::test_runtime(),
            resource_grant: None,
            external_disks: Vec::new(),
            resolved_image: "/images/test.ext4".into(),
            slot: 1,
            network_enabled: false,
            workspace_id: None,
            resource_paths: Vec::new(),
            idle_ttl_seconds: None,
            snapshot_template: None,
            snapshot_network_slot: None,
            workspace_recovery: None,
        };
        fs::create_dir_all(network_dir(&config.state_root, &record.network()))?;
        for network_enabled in [false, true] {
            record.network_enabled = network_enabled;
            let profile = seatbelt_profile(&config, &record, &jail)?;
            let outside = outside.display();
            for (script, allowed) in [
                ("read x < own && echo x > new", true),
                (&*format!("read x < {outside}"), false),
                (&*format!("echo x > {outside}"), false),
                ("echo x > rootfs.ext4", false),
                ("/bin/ls", false),
                (&*connect, network_enabled),
            ] {
                let status = Command::new("/usr/bin/sandbox-exec")
                    .args(["-p", &profile, "/bin/bash", "-c", script])
                    .current_dir(&jail)
                    .stderr(Stdio::null())
                    .status()?;
                assert_eq!(status.success(), allowed, "{script}");
            }
        }
        Ok(())
    }
}
