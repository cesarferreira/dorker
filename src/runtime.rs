//! Official-emulator backend: AVD materialisation, process control, ADB.

use crate::sdk::{Sdk, SystemImage};
use crate::store::{Instance, State, Store};
use anyhow::{Context, Result, bail};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Every instance uses the same AVD name: the emulator refuses to restore a
/// snapshot into an AVD with a different identity ("different AVD configuration").
/// Isolation comes from the private `ANDROID_AVD_HOME` directory instead.
pub const AVD_NAME: &str = "dorker";

/// Set by Ctrl-C; long operations poll it and clean up.
pub static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Folders to delete if the process is interrupted (a push's packed parts, a pull's partial
/// image). While any is registered, Ctrl-C or SIGTERM deletes them and exits with 130.
static CLEANUP: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

pub fn install_interrupt_handler() {
    let _ = ctrlc::set_handler(|| {
        INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
        let paths = CLEANUP.lock().map(|g| g.clone()).unwrap_or_default();
        if !paths.is_empty() {
            for p in &paths {
                let _ = std::fs::remove_dir_all(p);
            }
            eprintln!("\ninterrupted; removed temporary files");
            std::process::exit(130);
        }
    });
}

/// Delete `path` if the process is interrupted, until [`forget_on_interrupt`] is called.
pub fn remove_on_interrupt(path: &std::path::Path) {
    install_interrupt_handler();
    if let Ok(mut g) = CLEANUP.lock() {
        g.push(path.to_path_buf());
    }
}

pub fn forget_on_interrupt(path: &std::path::Path) {
    if let Ok(mut g) = CLEANUP.lock() {
        g.retain(|p| p != path);
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
}

pub const FIRST_PORT: u16 = 5554;
pub const LAST_PORT: u16 = 5680;

// ---------- AVD ----------

/// Render the AVD `config.ini` for an instance. Pure, so it is unit-tested.
pub fn render_avd_config(inst: &Instance, image: &SystemImage) -> String {
    let (w, h) = (inst.width, inst.height);
    let density = 420;
    let gpu_mode = inst.gpu.as_str();
    let lines = [
        format!("AvdId={AVD_NAME}"),
        format!("avd.ini.displayname={}", inst.name),
        "avd.ini.encoding=UTF-8".to_string(),
        format!("abi.type={}", image.abi),
        format!(
            "hw.cpu.arch={}",
            if image.abi == "arm64-v8a" {
                "arm64"
            } else {
                "x86_64"
            }
        ),
        format!("hw.cpu.ncore={}", inst.cpus),
        format!("hw.ramSize={}", inst.memory_mb),
        format!("disk.dataPartition.size={}M", inst.disk_mb),
        format!("hw.device.name={}", inst.device),
        "hw.device.manufacturer=Google".to_string(),
        format!("hw.lcd.width={w}"),
        format!("hw.lcd.height={h}"),
        format!("hw.lcd.density={density}"),
        "hw.gpu.enabled=yes".to_string(),
        format!("hw.gpu.mode={gpu_mode}"),
        "hw.keyboard=yes".to_string(),
        "hw.sdCard=no".to_string(),
        "showDeviceFrame=no".to_string(),
        format!("image.sysdir.1={}", image.sysdir),
        format!("tag.id={}", image.flavour),
        format!("tag.display={}", image.flavour),
        format!("target=android-{}", image.api),
        "fastboot.forceColdBoot=no".to_string(),
    ];
    lines.join("\n") + "\n"
}

/// Create a private AVD home so the emulator never sees or touches `~/.android/avd`.
pub fn write_avd(store: &Store, inst: &Instance, image: &SystemImage) -> Result<()> {
    let home = store.instance_dir(&inst.id).join("avd");
    let avd_dir = home.join(format!("{AVD_NAME}.avd"));
    std::fs::create_dir_all(&avd_dir)?;
    std::fs::write(avd_dir.join("config.ini"), render_avd_config(inst, image))?;
    write_avd_ini(&home, image.api)
}

pub fn write_avd_ini(home: &Path, api: u32) -> Result<()> {
    std::fs::write(
        home.join(format!("{AVD_NAME}.ini")),
        format!(
            "avd.ini.encoding=UTF-8\npath={}\ntarget=android-{}\n",
            home.join(format!("{AVD_NAME}.avd")).display(),
            api
        ),
    )?;
    Ok(())
}

/// Copy an image's AVD home to a new location using filesystem clones where
/// available (APFS `cp -c`, btrfs/xfs reflinks), falling back to a plain copy.
/// Rewrites the `.ini` path so the copy is self-contained.
pub fn clone_avd_home(src: &Path, dst: &Path, api: u32) -> Result<()> {
    if dst.exists() {
        bail!("{} already exists", dst.display());
    }
    let attempts: [&[&str]; 2] = if cfg!(target_os = "macos") {
        [&["-c", "-R"], &["-R"]]
    } else {
        [&["-R", "--reflink=auto"], &["-R"]]
    };
    let mut copied = false;
    let mut last_error = String::new();
    for flags in attempts {
        let out = Command::new("cp").args(flags).arg(src).arg(dst).output();
        match out {
            Ok(o) if o.status.success() => {
                copied = true;
                break;
            }
            Ok(o) => last_error = String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => last_error = e.to_string(),
        }
        // Never leave a partial copy behind (it would also eat the remaining space).
        let _ = std::fs::remove_dir_all(dst);
    }
    if !copied {
        bail!(
            "copying {} to {} failed: {}",
            src.display(),
            dst.display(),
            if last_error.is_empty() {
                "unknown error".to_string()
            } else {
                last_error
            }
        );
    }
    write_avd_ini(dst, api)
}

// ---------- disk space ----------

/// Free space (bytes) on the filesystem holding `path`, from POSIX `df -Pk`.
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    let out = Command::new("df").args(["-Pk"]).arg(path).output().ok()?;
    out.status
        .success()
        .then(|| parse_df_available(&String::from_utf8_lossy(&out.stdout)))
        .flatten()
}

/// Parse the "Available" column (KiB) of `df -Pk` output into bytes.
pub fn parse_df_available(out: &str) -> Option<u64> {
    // Header, then one data row: Filesystem 1024-blocks Used Available Capacity Mounted-on.
    // The filesystem name can contain spaces, so count columns from the right.
    let row = out.lines().nth(1)?;
    let cols: Vec<&str> = row.split_whitespace().collect();
    let available = cols.get(cols.len().checked_sub(3)?)?;
    available.parse::<u64>().ok().map(|kb| kb * 1024)
}

const MIB: u64 = 1024 * 1024;

/// Minimum free space required before starting work, in bytes. Overridable with
/// `DORKER_MIN_FREE_MB` (an emulator needs room for userdata and a snapshot).
pub fn min_free_bytes() -> u64 {
    std::env::var("DORKER_MIN_FREE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(crate::config::current().min_free_mb)
        .map_or(2048 * MIB, |mb| mb * MIB)
}

/// Fail early, with a clear message, when the state directory's filesystem is too full.
/// `extra_bytes` is space needed on top of the minimum (e.g. a full copy of an image).
pub fn ensure_free_space(dir: &Path, extra_bytes: u64, what: &str) -> Result<()> {
    let needed = min_free_bytes() + extra_bytes;
    let Some(free) = free_space_bytes(dir) else {
        crate::log::vlog!(
            "could not determine free space for {}; skipping the check",
            dir.display()
        );
        return Ok(());
    };
    crate::log::vlog!(
        "disk check for {what}: {} MiB free, {} MiB needed on {}",
        free / MIB,
        needed / MIB,
        dir.display()
    );
    if free < needed {
        return Err(crate::errors::with(crate::errors::CONFLICT)(
            anyhow::anyhow!(
                "not enough free disk space to {what}: {} MB free on the filesystem holding {}, need at least {} MB\n\n\
             Free some space, point DORKER_HOME at a larger disk, or lower the requirement with DORKER_MIN_FREE_MB.",
                free / MIB,
                dir.display(),
                needed / MIB
            ),
        ));
    }
    Ok(())
}

// ---------- ports ----------

fn port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Pick an even console port whose console and ADB ports are both free and not
/// claimed by another dorker instance. Caller must hold the create lock.
pub fn allocate_port(store: &Store, requested: Option<u16>) -> Result<u16> {
    let taken: Vec<u16> = store
        .load_all()?
        .iter()
        .filter(|i| i.state.expects_process())
        .map(|i| i.console_port)
        .collect();
    let usable = |p: u16| !taken.contains(&p) && port_free(p) && port_free(p + 1);
    if let Some(p) = requested {
        if p % 2 != 0 || !(FIRST_PORT..=LAST_PORT).contains(&p) {
            return Err(crate::errors::with(crate::errors::CONFIG)(anyhow::anyhow!(
                "--adb-port must be an even console port in {FIRST_PORT}..={LAST_PORT} (adb uses port+1)"
            )));
        }
        if !usable(p) {
            bail!("port {p} (or {}) is already in use", p + 1);
        }
        return Ok(p);
    }
    (FIRST_PORT..=LAST_PORT)
        .step_by(2)
        .find(|p| usable(*p))
        .context("no free emulator port pair available")
}

/// How many console/ADB port pairs `allocate_port` could still hand out right now.
pub fn free_port_pairs(store: &Store) -> usize {
    let taken: Vec<u16> = store
        .load_all()
        .unwrap_or_default()
        .iter()
        .filter(|i| i.state.expects_process())
        .map(|i| i.console_port)
        .collect();
    (FIRST_PORT..=LAST_PORT)
        .step_by(2)
        .filter(|p| !taken.contains(p) && port_free(*p) && port_free(p + 1))
        .count()
}

// ---------- processes ----------

/// `ps` row for a pid: (process group id, full command line).
fn ps_info(pid: u32) -> Option<(u32, String)> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pgid=,command="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.trim();
    let (pgid, cmd) = line.split_once(char::is_whitespace)?;
    Some((pgid.trim().parse().ok()?, cmd.trim().to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    /// Alive and running this instance's emulator.
    Ours,
    /// Alive but not (yet) the emulator: a reused pid, or a freshly forked child
    /// that has not finished `exec`.
    Foreign,
    /// Gone (or a zombie).
    Dead,
}

/// Full command line of a process. On Linux `/proc/<pid>/cmdline` is exact; `ps`
/// can truncate and has to be spawned, so it is only the fallback (macOS).
pub(crate) fn cmdline_of(pid: u32) -> Option<String> {
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        if !bytes.is_empty() {
            return Some(
                String::from_utf8_lossy(&bytes)
                    .replace('\0', " ")
                    .trim()
                    .to_string(),
            );
        }
    }
    ps_info(pid).map(|(_, cmd)| cmd)
}

pub fn process_state(inst: &Instance) -> ProcState {
    let Some(pid) = inst.pid else {
        return ProcState::Dead;
    };
    match cmdline_of(pid) {
        None => ProcState::Dead,
        Some(cmd) if cmd.contains("<defunct>") => ProcState::Dead,
        Some(cmd) if cmd.contains(&format!("-avd {AVD_NAME} -port {}", inst.console_port)) => {
            ProcState::Ours
        }
        Some(_) => ProcState::Foreign,
    }
}

/// True only if `pid` is alive AND is the emulator we launched for this instance.
/// Guards against PID reuse before signalling anything.
pub fn is_our_process(inst: &Instance) -> bool {
    process_state(inst) == ProcState::Ours
}

fn signal_group(pid: u32, sig: &str) {
    // Negative pid = the whole process group (launcher + qemu child).
    let _ = Command::new("kill")
        .args([sig, "--", &format!("-{pid}")])
        .status();
}

/// Is `pid` still an emulator started as `-avd dorker -port <port>`? (Guards against killing
/// an unrelated process that reused the pid.)
fn orphan_alive(pid: u32, port: u16) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains(&format!("-avd dorker -port {port} "))
                || String::from_utf8_lossy(&o.stdout)
                    .trim_end()
                    .ends_with(&format!("-avd dorker -port {port}"))
        })
        .unwrap_or(false)
}

/// Stop an emulator that belongs to no instance record: ask it to quit over its console, then
/// SIGTERM, then SIGKILL. Returns true when it is gone.
pub fn kill_orphan(sdk: &Sdk, pid: u32, port: u16) -> bool {
    let wait = |secs: u64| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            if !orphan_alive(pid, port) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        !orphan_alive(pid, port)
    };
    if !orphan_alive(pid, port) {
        return true;
    }
    let _ = adb(sdk, &format!("emulator-{port}"))
        .args(["emu", "kill"])
        .output();
    if wait(10) {
        return true;
    }
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    if wait(5) {
        return true;
    }
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
    wait(5)
}

/// Reconcile persisted state with reality: a process-expecting state with a dead
/// process becomes CRASHED (or STOPPED if we were stopping).
pub fn reconcile(store: &Store, inst: &mut Instance) -> Result<()> {
    // A CLI killed between creating the record and spawning the emulator leaves a
    // CREATED record with no process; it can never become usable, so fail it.
    if inst.state == State::Created && crate::store::now_secs().saturating_sub(inst.created_at) > 60
    {
        inst.set_state(State::Failed)?;
        store.save(inst)?;
        return Ok(());
    }
    let pstate = process_state(inst);
    // A STARTING instance whose pid is still a pre-exec copy of the CLI is not dead.
    let starting_pre_exec = inst.state == State::Starting && pstate == ProcState::Foreign;
    if inst.state.expects_process() && pstate != ProcState::Ours && !starting_pre_exec {
        let next = if inst.state == State::Stopping {
            State::Stopped
        } else {
            State::Crashed
        };
        inst.set_state(next)?;
        inst.pid = None;
        store.save(inst)?;
    }
    Ok(())
}

/// Emulator processes that look like dorker's (`-avd dorker -port N`) but belong to
/// no instance record, e.g. after the CLI was killed mid-start. Returns (pid, port).
pub fn orphans(store: &Store) -> Vec<(u32, u16)> {
    let known: Vec<u32> = store
        .load_all()
        .unwrap_or_default()
        .iter()
        .filter_map(|i| i.pid)
        .collect();
    let Ok(out) = Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    else {
        return vec![];
    };
    parse_orphans(&String::from_utf8_lossy(&out.stdout), &known)
}

pub fn parse_orphans(ps_output: &str, known_pids: &[u32]) -> Vec<(u32, u16)> {
    ps_output
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let (pid, cmd) = l.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            let port = cmd
                .split("-avd dorker -port ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            (!known_pids.contains(&pid)).then_some((pid, port))
        })
        .collect()
}

// ---------- adb ----------

pub fn adb(sdk: &Sdk, serial: &str) -> Command {
    let mut c = Command::new(sdk.adb());
    c.args(["-s", serial]);
    c
}

pub fn adb_getprop(sdk: &Sdk, serial: &str, prop: &str) -> Option<String> {
    let out = adb(sdk, serial)
        .args(["shell", "getprop", prop])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Android is usable when boot completed AND the package manager answers.
pub fn is_ready(sdk: &Sdk, serial: &str) -> bool {
    adb_getprop(sdk, serial, "sys.boot_completed").as_deref() == Some("1")
        && adb(sdk, serial)
            .args(["shell", "pm", "path", "android"])
            .output()
            .map(|o| o.status.success() && !o.stdout.is_empty())
            .unwrap_or(false)
}

// ---------- start / stop ----------

/// How the emulator should come up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootMode {
    /// Full boot; never load or save snapshots.
    Cold,
    /// Full boot; snapshots can be saved explicitly (used by `build`).
    ColdSaveable,
    /// The emulator's own default quickboot: load `default_boot` if present and save it on
    /// exit. Only used for `bench --baseline`, to measure the plain emulator without dorker.
    Quickboot,
    /// Restore the named snapshot (falls back to a cold boot if it cannot load);
    /// never saves on exit so the instance copy stays reproducible.
    Restore(String),
}

pub fn spawn_emulator(sdk: &Sdk, store: &Store, inst: &Instance, mode: &BootMode) -> Result<u32> {
    let dir = store.instance_dir(&inst.id);
    let log = std::fs::File::create(dir.join("emulator.log"))?;
    let log_err = log.try_clone()?;

    let mut cmd = Command::new(sdk.emulator());
    cmd.args(["-avd", AVD_NAME])
        .args(["-port", &inst.console_port.to_string()])
        .args(["-no-audio", "-no-boot-anim", "-no-metrics"])
        .args(["-netdelay", "none", "-netspeed", "full"]);
    match mode {
        BootMode::Cold => {
            cmd.arg("-no-snapshot");
        }
        BootMode::ColdSaveable => {
            cmd.args(["-no-snapshot-load", "-no-snapshot-save"]);
        }
        BootMode::Restore(name) => {
            cmd.args(["-snapshot", name, "-no-snapshot-save"]);
        }
        BootMode::Quickboot => {}
    }
    cmd.args(["-gpu", &inst.gpu]);
    if inst.headless {
        cmd.arg("-no-window");
    }
    cmd.env("ANDROID_AVD_HOME", dir.join("avd"))
        .env("ANDROID_SDK_ROOT", &sdk.root)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err)
        // Own process group so we can signal launcher + qemu together and so
        // Ctrl-C in the CLI does not hit the emulator directly.
        .process_group(0);
    if crate::log::enabled() {
        let args: Vec<std::ffi::OsString> = cmd.get_args().map(|a| a.to_os_string()).collect();
        crate::log::vlog!("boot mode: {mode:?}");
        crate::log::vlog!(
            "env ANDROID_AVD_HOME={} ANDROID_SDK_ROOT={}",
            dir.join("avd").display(),
            sdk.root.display()
        );
        crate::log::vlog!(
            "spawn: {}",
            crate::log::render_command(&sdk.emulator(), &args)
        );
        crate::log::vlog!("emulator output: {}", dir.join("emulator.log").display());
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", sdk.emulator().display()))?;
    crate::log::vlog!("spawned pid {}", child.id());
    Ok(child.id())
}

/// Whether the emulator log shows a snapshot was restored.
pub fn restored_from_snapshot(store: &Store, inst: &Instance) -> bool {
    std::fs::read_to_string(store.instance_dir(&inst.id).join("emulator.log"))
        .map(|t| t.contains("Successfully loaded snapshot"))
        .unwrap_or(false)
}

/// Wait for verified readiness. Fails early if the emulator process dies.
pub fn wait_ready(
    sdk: &Sdk,
    store: &Store,
    inst: &mut Instance,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
    on_booting: impl Fn(),
) -> Result<()> {
    let start = Instant::now();
    let mut seen_device = false;
    loop {
        match process_state(inst) {
            ProcState::Ours => {}
            // Right after spawn the child can still be a copy of this process until
            // `exec` finishes (slow on network-backed SDK mounts); give it time.
            ProcState::Foreign if start.elapsed() < Duration::from_secs(15) => {
                crate::log::vlog!(
                    "pid {:?} is not the emulator yet (pre-exec window); waiting",
                    inst.pid
                );
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            state => {
                let seen = inst
                    .pid
                    .and_then(cmdline_of)
                    .unwrap_or_else(|| "no such process".into());
                inst.set_state(State::Failed)?;
                inst.pid = None;
                store.save(inst)?;
                let what = if state == ProcState::Dead {
                    "exited during startup"
                } else {
                    "was replaced by an unrelated process"
                };
                let hint = kvm_problem()
                    .map(|p| format!("\n\nLikely cause: {p}. Run `dorker doctor` to check."))
                    .unwrap_or_default();
                bail!(
                    "emulator {what} (last seen: {seen})\n\n{}{hint}",
                    log_tail(&store.instance_dir(&inst.id).join("emulator.log"), 15)
                );
            }
        }
        if cancelled() {
            kill_instance(sdk, inst, Duration::from_secs(5));
            inst.set_state(State::Failed)?;
            inst.pid = None;
            store.save(inst)?;
            bail!("interrupted while waiting for Android to boot");
        }
        let serial = inst.serial();
        if !seen_device && adb_getprop(sdk, &serial, "ro.build.version.sdk").is_some() {
            seen_device = true;
            crate::log::vlog!(
                "adb sees {serial} after {:.1}s; waiting for boot_completed and the package manager",
                start.elapsed().as_secs_f64()
            );
            inst.set_state(State::Booting)?;
            store.save(inst)?;
            on_booting();
        }
        if seen_device && is_ready(sdk, &serial) {
            crate::log::vlog!("{serial} ready after {:.1}s", start.elapsed().as_secs_f64());
            inst.set_state(State::Ready)?;
            store.save(inst)?;
            return Ok(());
        }
        if start.elapsed() > timeout {
            kill_instance(sdk, inst, Duration::from_secs(5));
            inst.set_state(State::Failed)?;
            inst.pid = None;
            store.save(inst)?;
            bail!(
                "timed out after {}s waiting for Android to boot\n\n{}",
                timeout.as_secs(),
                log_tail(&store.instance_dir(&inst.id).join("emulator.log"), 15)
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Launch a package's launcher activity and wait until its first frame is drawn
/// (`am start -W`), so a screenshot taken right afterwards shows the app and not
/// the system splash screen.
pub fn launch_app(sdk: &Sdk, serial: &str, pkg: &str) -> Result<()> {
    let resolved = adb(sdk, serial)
        .args([
            "shell",
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.LAUNCHER",
            pkg,
        ])
        .output()?;
    let component = String::from_utf8_lossy(&resolved.stdout)
        .lines()
        .map(str::trim)
        .rfind(|l| l.contains('/') && l.starts_with(pkg))
        .map(str::to_string);
    let Some(component) = component else {
        bail!("package {pkg} has no launcher activity (is it installed?)");
    };
    let out = adb(sdk, serial)
        .args(["shell", "am", "start", "-W", "-n", &component])
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || text.contains("Error") || !text.contains("Status: ok") {
        bail!("could not launch {component}: {}", text.trim());
    }
    // `am start -W` can return while the system splash screen still covers the
    // app. The splash is its own window; wait (briefly) until it is gone.
    // `pkg` comes from a validated `CMD launch` package name, so it is shell-safe.
    let probe = format!("dumpsys window windows | grep -c 'Splash Screen {pkg}'");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let o = adb(sdk, serial).args(["shell", &probe]).output()?;
        if String::from_utf8_lossy(&o.stdout).trim() == "0" {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Reboot the guest and wait until it is usable again. Rebooting forces Android to
/// flush delayed writes (package database, settings) to the virtual disk, so the
/// state survives a cold boot and not only a snapshot restore.
pub fn reboot_and_wait(sdk: &Sdk, serial: &str, timeout: Duration) -> Result<()> {
    adb(sdk, serial).args(["shell", "sync"]).output()?;
    let _ = adb(sdk, serial).arg("reboot").output();
    let start = Instant::now();
    // Wait for the device to actually go away, otherwise we would see the old boot.
    while adb_getprop(sdk, serial, "sys.boot_completed").is_some() {
        if start.elapsed() > Duration::from_secs(30) {
            bail!("guest did not reboot within 30s");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    while !is_ready(sdk, serial) {
        if start.elapsed() > timeout {
            bail!(
                "guest did not come back after reboot within {}s",
                timeout.as_secs()
            );
        }
        if interrupted() {
            bail!("interrupted while waiting for the guest to reboot");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Stop the emulator: graceful `adb emu kill`, then SIGTERM, then SIGKILL.
/// Only signals a process verified to be this instance's emulator.
pub fn kill_instance(sdk: &Sdk, inst: &Instance, grace: Duration) {
    let Some(pid) = inst.pid else { return };
    if !is_our_process(inst) {
        return;
    }
    // Flush the guest's file system so an instance restarted later keeps its data.
    if let Ok(mut c) = adb(sdk, &inst.serial())
        .args(["shell", "sync"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if matches!(c.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = c.kill();
        let _ = c.wait();
    }
    crate::log::vlog!(
        "stopping {} (pid {pid}): adb emu kill, then SIGTERM/SIGKILL if it lingers",
        inst.name
    );
    let _ = adb(sdk, &inst.serial()).args(["emu", "kill"]).output();
    if wait_gone(inst, grace) {
        return;
    }
    crate::log::vlog!(
        "pid {pid} still alive after {}s; sending SIGTERM to its process group",
        grace.as_secs()
    );
    signal_group(pid, "-TERM");
    if wait_gone(inst, Duration::from_secs(5)) {
        return;
    }
    crate::log::vlog!("pid {pid} ignored SIGTERM; sending SIGKILL");
    signal_group(pid, "-KILL");
    wait_gone(inst, Duration::from_secs(5));
}

fn wait_gone(inst: &Instance, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !is_our_process(inst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    !is_our_process(inst)
}

pub fn log_tail(path: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let v: Vec<&str> = text.lines().collect();
    let start = v.len().saturating_sub(lines);
    format!(
        "--- {} (last {} lines) ---\n{}",
        path.display(),
        v.len() - start,
        v[start..].join("\n")
    )
}

/// Why this process cannot use KVM, with the fix, or `None` when it can (and always on
/// non-Linux hosts). Opening the device is the authoritative test: being listed in
/// `/etc/group` does not help a session that started before the user was added.
pub fn kvm_problem() -> Option<String> {
    if std::env::consts::OS != "linux" {
        return None;
    }
    let dev = Path::new("/dev/kvm");
    let open_err = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dev)
        .err();
    let user = std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| {
            Command::new("id")
                .arg("-un")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_default();
    let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let session = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    diagnose_kvm(dev.exists(), open_err.as_ref(), &user, &group, &session)
}

fn diagnose_kvm(
    exists: bool,
    open_err: Option<&std::io::Error>,
    user: &str,
    etc_group: &str,
    proc_status: &str,
) -> Option<String> {
    if !exists {
        return Some(
            "/dev/kvm is missing: enable virtualisation (VT-x/AMD-V) in the BIOS, or nested \
             virtualisation if this is a VM, and load the kvm module"
                .into(),
        );
    }
    let err = open_err?;
    if err.kind() != std::io::ErrorKind::PermissionDenied {
        return Some(format!("cannot open /dev/kvm: {err}"));
    }
    // kvm:x:993:alice,bob
    let kvm = etc_group.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 4 && f[0] == "kvm").then(|| (f[2].to_string(), f[3].to_string()))
    });
    let listed = kvm
        .as_ref()
        .is_some_and(|(_, members)| members.split(',').any(|m| m.trim() == user));
    let in_session = kvm.as_ref().is_some_and(|(gid, _)| {
        proc_status
            .lines()
            .find_map(|l| l.strip_prefix("Groups:"))
            .is_some_and(|g| g.split_whitespace().any(|x| x == gid))
    });
    Some(if listed && !in_session {
        format!(
            "no permission to use /dev/kvm: {user} is in the kvm group, but this login session \
             started before that. Log out and back in (or run `newgrp kvm` and retry from that shell)"
        )
    } else {
        format!(
            "no permission to use /dev/kvm: add {} to the kvm group with \
             `sudo usermod -aG kvm {}`, then log out and back in",
            if user.is_empty() { "your user" } else { user },
            if user.is_empty() { "$USER" } else { user },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Dir;

    #[test]
    fn kvm_diagnosis() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let group = "sudo:x:27:alice\nkvm:x:993:alice\n";
        let stale = "Name:\tdorker\nGroups:\t27 1001\n";
        let fresh = "Name:\tdorker\nGroups:\t27 993 1001\n";

        assert!(
            diagnose_kvm(false, None, "alice", group, stale)
                .unwrap()
                .contains("missing")
        );
        assert_eq!(
            diagnose_kvm(true, None, "alice", group, stale),
            None,
            "opens fine"
        );

        let m = diagnose_kvm(true, Some(&denied), "alice", group, stale).unwrap();
        assert!(m.contains("is in the kvm group"), "{m}");
        assert!(m.contains("newgrp kvm"), "{m}");

        let m = diagnose_kvm(true, Some(&denied), "bob", group, stale).unwrap();
        assert!(m.contains("sudo usermod -aG kvm bob"), "{m}");

        // In the group for this session yet still denied (e.g. odd device mode): suggest usermod
        // rather than claiming the session is stale.
        let m = diagnose_kvm(true, Some(&denied), "alice", group, fresh).unwrap();
        assert!(!m.contains("newgrp"), "{m}");

        let other = std::io::Error::other("boom");
        assert!(
            diagnose_kvm(true, Some(&other), "alice", group, stale)
                .unwrap()
                .contains("boom")
        );
    }

    fn inst() -> Instance {
        Instance {
            id: "abc123def456".into(),
            name: "t".into(),
            image: "android:35".into(),
            api: 35,
            flavour: "google_apis".into(),
            abi: "arm64-v8a".into(),
            memory_mb: 2048,
            cpus: 2,
            disk_mb: 4096,
            headless: true,
            auto_remove: false,
            console_port: 5554,
            pid: None,
            state: State::Created,
            created_at: 0,
            device: "pixel_7".into(),
            width: 1080,
            height: 2400,
            gpu: "swiftshader_indirect".into(),
            api_minor: None,
            android_auto: None,
            image_id: None,
            snapshot: None,
            owner: None,
        }
    }

    fn image() -> SystemImage {
        SystemImage {
            api: 35,
            minor: None,
            flavour: "google_apis".into(),
            abi: "arm64-v8a".into(),
            sysdir: "system-images/android-35/google_apis/arm64-v8a/".into(),
            package: "system-images;android-35;google_apis;arm64-v8a".into(),
        }
    }

    #[test]
    fn avd_config_reflects_resources() {
        let cfg = render_avd_config(&inst(), &image());
        for want in [
            "hw.ramSize=2048",
            "hw.cpu.ncore=2",
            "disk.dataPartition.size=4096M",
            "image.sysdir.1=system-images/android-35/google_apis/arm64-v8a/",
            "hw.cpu.arch=arm64",
            "target=android-35",
        ] {
            assert!(cfg.contains(want), "missing {want}");
        }
    }

    #[test]
    fn avd_is_private_to_instance_dir() {
        let d = Dir::new();
        let store = Store::at(d.path().to_path_buf()).unwrap();
        write_avd(&store, &inst(), &image()).unwrap();
        let home = d.path().join("instances/abc123def456/avd");
        assert!(home.join("dorker.ini").is_file());
        assert!(home.join("dorker.avd/config.ini").is_file());
        let ini = std::fs::read_to_string(home.join("dorker.ini")).unwrap();
        assert!(ini.contains(&format!("path={}", home.join("dorker.avd").display())));
    }

    #[test]
    fn clone_copies_and_repoints_ini() {
        let d = Dir::new();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("dorker.avd")).unwrap();
        std::fs::write(src.join("dorker.avd/userdata.img"), b"data").unwrap();
        write_avd_ini(&src, 35).unwrap();
        let dst = d.path().join("dst");
        clone_avd_home(&src, &dst, 35).unwrap();
        assert_eq!(
            std::fs::read(dst.join("dorker.avd/userdata.img")).unwrap(),
            b"data"
        );
        let ini = std::fs::read_to_string(dst.join("dorker.ini")).unwrap();
        assert!(ini.contains(&dst.display().to_string()));
        // Mutating the clone never touches the source.
        std::fs::write(dst.join("dorker.avd/userdata.img"), b"changed").unwrap();
        assert_eq!(
            std::fs::read(src.join("dorker.avd/userdata.img")).unwrap(),
            b"data"
        );
        assert!(clone_avd_home(&src, &dst, 35).is_err());
    }

    #[test]
    fn port_allocation_skips_busy_and_taken() {
        let d = Dir::new();
        let store = Store::at(d.path().to_path_buf()).unwrap();
        let mut a = inst();
        a.state = State::Ready;
        a.console_port = FIRST_PORT;
        store.save(&a).unwrap();
        let p = allocate_port(&store, None).unwrap();
        assert_ne!(p, FIRST_PORT);
        assert_eq!(p % 2, 0);
        assert!(allocate_port(&store, Some(FIRST_PORT)).is_err());
        assert!(allocate_port(&store, Some(5555)).is_err());
        assert!(allocate_port(&store, Some(9000)).is_err());
    }

    #[test]
    fn reconcile_marks_dead_process_crashed() {
        let d = Dir::new();
        let store = Store::at(d.path().to_path_buf()).unwrap();
        let mut a = inst();
        a.state = State::Ready;
        a.pid = Some(u32::MAX - 1); // no such process
        store.save(&a).unwrap();
        reconcile(&store, &mut a).unwrap();
        assert_eq!(a.state, State::Crashed);
        assert_eq!(store.find("t").unwrap().state, State::Crashed);
        assert!(a.pid.is_none());
    }

    #[test]
    fn finds_orphans_only() {
        let ps = "  101 /sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64-headless -avd dorker -port 5554 -no-audio\n\
  202 /sdk/emulator/emulator -avd dorker -port 5556 -no-window\n\
  303 /sdk/emulator/emulator -avd Pixel_9 -port 5558\n\
  404 vim notes\n";
        assert_eq!(parse_orphans(ps, &[101]), vec![(202, 5556)]);
        assert_eq!(parse_orphans(ps, &[]).len(), 2);
    }

    #[test]
    fn stale_created_record_becomes_failed() {
        let d = Dir::new();
        let store = Store::at(d.path().to_path_buf()).unwrap();
        let mut a = inst();
        a.created_at = 1; // long ago
        store.save(&a).unwrap();
        reconcile(&store, &mut a).unwrap();
        assert_eq!(a.state, State::Failed);
        assert_eq!(store.find("t").unwrap().state, State::Failed);
    }

    #[test]
    fn process_state_distinguishes_ours_foreign_and_dead() {
        let mut a = inst();
        a.console_port = 5998;
        // Our own pid is alive but is not the emulator.
        a.pid = Some(std::process::id());
        assert_eq!(process_state(&a), ProcState::Foreign);
        // A process whose command line carries the instance's emulator arguments.
        let mut child = Command::new("sh")
            .args(["-c", "read line # -avd dorker -port 5998"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        a.pid = Some(child.id());
        // Linux reads /proc, macOS falls back to ps; either way allow exec to finish.
        let mut state = ProcState::Foreign;
        for _ in 0..50 {
            state = process_state(&a);
            if state == ProcState::Ours {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(state, ProcState::Ours);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(process_state(&a), ProcState::Dead);
        a.pid = None;
        assert_eq!(process_state(&a), ProcState::Dead);
    }

    #[test]
    fn df_parsing() {
        let linux = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/root        225443844 105968812 119458648      47% /\n";
        assert_eq!(parse_df_available(linux), Some(119458648 * 1024));
        // Filesystem names with spaces (network mounts) must not shift the columns.
        let spaced = "Filesystem 1024-blocks Used Available Capacity Mounted on\nmy share:/a b 1000 400 600 40% /mnt/x\n";
        assert_eq!(parse_df_available(spaced), Some(600 * 1024));
        assert_eq!(parse_df_available("garbage"), None);
        assert_eq!(parse_df_available(""), None);
    }

    #[test]
    fn free_space_check_uses_the_requirement() {
        let d = Dir::new();
        // The real filesystem has some space; an absurd extra requirement must fail with
        // the resource-conflict exit code and name the numbers.
        let err = ensure_free_space(d.path(), u64::MAX / 4, "run an instance").unwrap_err();
        assert_eq!(crate::errors::code_of(&err), crate::errors::CONFLICT);
        assert!(
            err.to_string().contains("not enough free disk space"),
            "{err}"
        );
        assert!(
            ensure_free_space(d.path(), 0, "run an instance").is_ok()
                || free_space_bytes(d.path()).unwrap_or(u64::MAX) < min_free_bytes()
        );
    }

    #[test]
    fn pid_identity_is_checked() {
        let mut a = inst();
        // Our own pid is alive but is not an emulator for this instance.
        a.pid = Some(std::process::id());
        assert!(!is_our_process(&a));
    }
}
