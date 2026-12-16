//! Lifecycle and failure-path tests against a *fake* Android SDK: stub `emulator` and `adb`
//! shell scripts. They need no emulator or hardware virtualisation, so they run in CI and
//! cover the failure cases the PRD asks for (crash during startup, startup timeout, port
//! conflicts, concurrent creation, missing image) deterministically.
//!
//! The stubs mimic only what dorker uses: the emulator stub records its pid per console port
//! and idles; the adb stub answers `getprop`, `pm path`, `exec-out screencap`, `install`,
//! `logcat` and `emu kill`, and echoes other shell commands back.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EMULATOR: &str = r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  echo "Android emulator version 99.0.0.0 (build_id 1) (CL:N/A)"
  exit 0
fi
port=
while [ $# -gt 0 ]; do
  [ "$1" = "-port" ] && port=$2
  shift
done
echo "fake emulator starting on port $port" >&2
if [ -n "$FAKE_EMU_CRASH" ]; then
  echo "FATAL        | fake emulator crashed: boom" >&2
  exit 1
fi
echo $$ > "$FAKE_PIDDIR/$port.pid"
echo "$ANDROID_AVD_HOME" > "$FAKE_PIDDIR/$port.avdhome"
trap 'exit 0' TERM INT
while :; do sleep 1; done
"#;

const ADB: &str = r#"#!/bin/sh
serial=
if [ "$1" = "-s" ]; then serial=$2; shift 2; fi
port=${serial#emulator-}
# A device exists only while its emulator stub is alive.
if [ -n "$serial" ]; then
  [ -f "$FAKE_PIDDIR/$port.pid" ] && kill -0 "$(cat "$FAKE_PIDDIR/$port.pid")" 2>/dev/null || { echo "error: device '$serial' not found" >&2; exit 1; }
fi
echo "$*" >> "$FAKE_PIDDIR/adb.log"
case "$1" in
  probe) printf '%s\n' "$serial" "$#" "$2" "$3"; exit 7 ;;
  shell)
    shift
    case "$*" in
      "getprop sys.boot_completed")
        # After `adb reboot` the device is briefly unreachable, once.
        if [ -f "$FAKE_PIDDIR/$port.reboot" ]; then rm -f "$FAKE_PIDDIR/$port.reboot"; exit 1; fi
        if [ -n "$FAKE_NOT_BOOTING" ]; then echo 0; else echo 1; fi ;;
      "getprop ro.build.version.sdk") echo 35 ;;
      "settings put "*) echo "$5" > "$FAKE_PIDDIR/$port.$3.$4" ;;
      "settings get "*) cat "$FAKE_PIDDIR/$port.$3.$4" ;;
      "pm path android") echo "package:/system/framework/framework-res.apk" ;;
      sync) ;;
      "sh -c 'exit 7'") exit 7 ;;
      "am instrument "*) if [ -n "$FAKE_INSTRUMENT" ]; then exec "$FAKE_INSTRUMENT" "$serial" "$*"; fi; echo "fake: $*" ;;
      *) echo "fake: $*" ;;
    esac ;;
  emu)
    if [ "$2" = "avd" ] && [ "$3" = "snapshot" ] && [ "$4" = "save" ]; then
      mkdir -p "$(cat "$FAKE_PIDDIR/$port.avdhome")/dorker.avd/snapshots/$5" && echo OK
    fi
    if [ "$2" = "kill" ] && [ -f "$FAKE_PIDDIR/$port.pid" ]; then kill "$(cat "$FAKE_PIDDIR/$port.pid")" 2>/dev/null; fi ;;
  exec-out)
    if [ "$3" = "-p" ]; then
      printf '\211PNG\r\n\032\nfake-image-data'
    else
      # Raw frame: width 2, height 2, format 1, then four RGBA pixels.
      printf '\002\000\000\000\002\000\000\000\001\000\000\000'
      blank=
      [ -n "$FAKE_BLANK" ] && blank=1
      [ -n "$FAKE_BLANK_FILE" ] && [ -f "$FAKE_BLANK_FILE" ] && blank=1
      if [ -n "$blank" ]; then
        printf '\000\000\000\377\000\000\000\377\000\000\000\377\000\000\000\377'
      else
        printf '\377\000\000\377\000\377\000\377\000\000\377\377\377\377\377\377'
      fi
    fi ;;
  reboot) touch "$FAKE_PIDDIR/$port.reboot" ;;
  install|install-multiple) echo "Success" ;;
  push) echo "1 file pushed" ;;
  logcat)
    [ "$2" = "-d" ] && [ -n "$FAKE_LOGCAT_HANG" ] && exec sleep 30 </dev/null >/dev/null 2>&1
    echo "fake logcat line" ;;
  version) echo "Android Debug Bridge version 1.0.41" ;;
esac
"#;

/// The tests bind and probe real TCP ports, so run them one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

struct Fake {
    root: PathBuf,
    sdk: PathBuf,
    home: PathBuf,
    piddir: PathBuf,
}

/// The host `PATH` without directories holding an `android` CLI, which dorker would otherwise
/// pick up in place of the fake SDK's (or in tests that need it to be missing).
fn host_path() -> String {
    let path = std::env::var_os("PATH").unwrap();
    let dirs = std::env::split_paths(&path).filter(|d| !d.join("android").exists());
    std::env::join_paths(dirs).unwrap().into_string().unwrap()
}

fn write_exec(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Fake {
    fn new(name: &str, with_image: bool) -> Self {
        let root = std::env::temp_dir().join(format!("dorker-fake-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sdk = root.join("sdk");
        let home = root.join("home");
        let piddir = root.join("pids");
        std::fs::create_dir_all(&piddir).unwrap();
        write_exec(&sdk.join("emulator/emulator"), EMULATOR);
        write_exec(&sdk.join("platform-tools/adb"), ADB);
        if with_image {
            let abi = if cfg!(target_arch = "aarch64") {
                "arm64-v8a"
            } else {
                "x86_64"
            };
            let img = sdk.join(format!("system-images/android-35/google_apis/{abi}"));
            std::fs::create_dir_all(&img).unwrap();
            std::fs::write(img.join("system.img"), b"x").unwrap();
            // A build reads the image's revision from its package.xml.
            std::fs::write(
                img.join("package.xml"),
                "<localPackage><revision><major>1</major></revision></localPackage>",
            )
            .unwrap();
        }
        Fake {
            root,
            sdk,
            home,
            piddir,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dorker"));
        c.args(args)
            .env(
                "PATH",
                format!("{}/bin:{}", self.root.display(), host_path()),
            )
            .env("DORKER_HOME", &self.home)
            .env("DORKER_CONFIG", self.root.join("test-config.toml"))
            .env("ANDROID_HOME", &self.sdk)
            .env("ANDROID_SDK_ROOT", &self.sdk)
            .env("FAKE_PIDDIR", &self.piddir)
            .env("DORKER_MIN_FREE_MB", "1")
            .env_remove("FAKE_EMU_CRASH")
            .env_remove("FAKE_NOT_BOOTING")
            .env_remove("FAKE_BLANK")
            .env_remove("FAKE_BLANK_FILE")
            .env_remove("FAKE_LIST_FILE")
            .env_remove("FAKE_INSTRUMENT")
            .env_remove("FAKE_LOGCAT_HANG")
            .env_remove("DORKER_MCP")
            .env_remove("DORKER_COLLECT_TIMEOUT_SECS");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    /// Pids recorded by emulator stubs that are still alive.
    fn live_emulators(&self) -> Vec<u32> {
        let mut live = Vec::new();
        for e in std::fs::read_dir(&self.piddir).unwrap().flatten() {
            // Settings and other fake adb output can also be numeric (including zero).
            if !e.path().extension().is_some_and(|ext| ext == "pid") {
                continue;
            }
            if let Ok(s) = std::fs::read_to_string(e.path()) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    let alive = Command::new("kill")
                        .args(["-0", &pid.to_string()])
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    // A zombie (killed but not reaped) is dead for our purposes.
                    let zombie = Command::new("ps")
                        .args(["-o", "stat=", "-p", &pid.to_string()])
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().starts_with('Z'))
                        .unwrap_or(false);
                    if alive && !zombie {
                        live.push(pid);
                    }
                }
            }
        }
        live
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        for pid in self.live_emulators() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn ps_json(f: &Fake) -> Vec<serde_json::Value> {
    serde_json::from_slice(&f.run(&["ps", "-a", "--json"]).stdout).unwrap()
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("timed out waiting for: {what}");
}

#[test]
fn full_lifecycle_against_the_fake_sdk() {
    let _guard = serial();
    let f = Fake::new("lifecycle", true);
    let run = f.run(&["run", "-d", "--name", "one", "--json", "android:35"]);
    assert_eq!(code(&run), 0, "{}", text(&run.stderr));
    let inst: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(inst["status"], "READY");
    assert!(
        inst["serial"].as_str().unwrap().starts_with("emulator-55"),
        "{inst}"
    );
    assert_eq!(f.live_emulators().len(), 1);

    let ps = ps_json(&f);
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0]["status"], "READY");

    // adb preserves the target, argument boundaries, flags and exit status.
    let raw = f.run(&["adb", "one", "probe", "-r", "two words"]);
    assert_eq!(code(&raw), 7, "{}", text(&raw.stderr));
    assert_eq!(
        text(&raw.stdout),
        format!("{}\n3\n-r\ntwo words\n", inst["serial"].as_str().unwrap())
    );
    assert_ne!(code(&f.run(&["adb", "one", "-s", "other", "shell"])), 0);

    // exec: output and exit-status propagation; --json captures both streams.
    let ex = f.run(&["exec", "one", "pm list packages"]);
    assert_eq!(text(&ex.stdout).trim(), "fake: pm list packages");
    assert_eq!(code(&f.run(&["exec", "one", "sh -c 'exit 7'"])), 7);
    let ex = f.run(&["exec", "--json", "one", "ls /sdcard"]);
    let v: serde_json::Value = serde_json::from_slice(&ex.stdout).unwrap();
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"].as_str().unwrap().trim(), "fake: ls /sdcard");

    // screenshot to a file and to stdout; logs; install.
    let png = f.root.join("shot.png");
    assert_eq!(
        code(&f.run(&["screenshot", "one", png.to_str().unwrap()])),
        0
    );
    assert!(
        std::fs::read(&png)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    let piped = f.run(&["screenshot", "one", "-"]);
    assert!(piped.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(text(&f.run(&["logs", "one", "--tail", "5"]).stdout).contains("fake logcat line"));
    let apk = f.root.join("a.apk");
    std::fs::write(&apk, b"x").unwrap();
    assert_eq!(code(&f.run(&["install", "one", apk.to_str().unwrap()])), 0);

    // An .xapk bundle installs its split APKs together (base first) and pushes its OBB.
    let bundle = f.root.join("app.xapk");
    {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(std::fs::File::create(&bundle).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        let manifest = r#"{"package_name":"com.x","split_apks":[{"file":"config.apk","id":"config"},{"file":"com.x.apk","id":"base"}],"expansions":[{"file":"main.obb","install_path":"Android/obb/com.x/main.obb"}]}"#;
        for (name, data) in [
            ("manifest.json", manifest.as_bytes()),
            ("config.apk", b"c".as_slice()),
            ("com.x.apk", b"b".as_slice()),
            ("main.obb", b"o".as_slice()),
        ] {
            z.start_file(name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }
    let out = f.run(&["install", "one", bundle.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let log = std::fs::read_to_string(f.piddir.join("adb.log")).unwrap();
    let multi = log
        .lines()
        .find(|l| l.contains("install-multiple"))
        .unwrap_or_else(|| panic!("no install-multiple in:\n{log}"));
    assert!(
        multi.find("com.x.apk").unwrap() < multi.find("config.apk").unwrap(),
        "{multi}"
    );
    assert!(
        log.contains("push") && log.contains("/sdcard/Android/obb/com.x/main.obb"),
        "{log}"
    );
    // A file that is not a zip fails with a clear message and the adb exit code.
    let junk = f.root.join("junk.xapk");
    std::fs::write(&junk, b"nope").unwrap();
    let bad = f.run(&["install", "one", junk.to_str().unwrap()]);
    assert_eq!(code(&bad), 6);
    assert!(
        text(&bad.stderr).contains("not a valid .xapk"),
        "{}",
        text(&bad.stderr)
    );

    // stop keeps the record; the emulator process is gone.
    assert_eq!(code(&f.run(&["stop", "one"])), 0);
    wait_until("emulator to exit", || f.live_emulators().is_empty());
    assert_eq!(ps_json(&f)[0]["status"], "STOPPED");
    assert_ne!(
        code(&f.run(&["exec", "one", "ls"])),
        0,
        "exec needs a READY instance"
    );

    // start again, then rm -f removes everything.
    assert_eq!(code(&f.run(&["start", "one"])), 0);
    assert_eq!(f.live_emulators().len(), 1);
    assert_eq!(code(&f.run(&["rm", "one"])), 1, "running instance needs -f");
    assert_eq!(code(&f.run(&["rm", "-f", "one"])), 0);
    wait_until("emulator to exit", || f.live_emulators().is_empty());
    assert!(ps_json(&f).is_empty());
    assert_eq!(
        std::fs::read_dir(f.home.join("instances")).unwrap().count(),
        0
    );
}

#[test]
fn emulator_crash_during_startup_is_a_clear_startup_failure() {
    let _guard = serial();
    let f = Fake::new("crash", true);
    let out = f
        .cmd(&["run", "-d", "--name", "boom", "android:35"])
        .env("FAKE_EMU_CRASH", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 5, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("emulator exited during startup"), "{err}");
    assert!(
        err.contains("fake emulator crashed: boom"),
        "the emulator's own log is shown: {err}"
    );
    // The failed instance is kept for diagnosis, marked FAILED, with no process left.
    let ps = ps_json(&f);
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0]["status"], "FAILED");
    assert!(f.live_emulators().is_empty());
    assert_eq!(code(&f.run(&["rm", "boom"])), 0);
    assert!(ps_json(&f).is_empty());

    // With --rm the failed instance is removed automatically.
    let out = f
        .cmd(&["run", "-d", "--rm", "--name", "gone", "android:35"])
        .env("FAKE_EMU_CRASH", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 5);
    assert!(ps_json(&f).is_empty());
}

#[test]
fn startup_timeout_kills_the_emulator_and_reports_it() {
    let _guard = serial();
    let f = Fake::new("timeout", true);
    let out = f
        .cmd(&[
            "run",
            "-d",
            "--name",
            "slow",
            "--timeout",
            "3",
            "android:35",
        ])
        .env("FAKE_NOT_BOOTING", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 5, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("timed out after 3s"),
        "{}",
        text(&out.stderr)
    );
    wait_until("the timed-out emulator to be killed", || {
        f.live_emulators().is_empty()
    });
    assert_eq!(ps_json(&f)[0]["status"], "FAILED");
}

#[test]
fn unavailable_port_and_name_collisions_are_conflicts() {
    let _guard = serial();
    let f = Fake::new("conflicts", true);
    // Hold a console port; asking for it must fail as a resource conflict before spawning anything.
    let held = std::net::TcpListener::bind(("127.0.0.1", 5600)).unwrap();
    let out = f.run(&["run", "-d", "--adb-port", "5600", "android:35"]);
    assert_eq!(code(&out), 8, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("already in use"),
        "{}",
        text(&out.stderr)
    );
    assert!(f.live_emulators().is_empty());
    drop(held);

    // Without --adb-port a busy port is simply skipped.
    let busy = std::net::TcpListener::bind(("127.0.0.1", 5554)).unwrap();
    let ok = f.run(&["run", "-d", "--json", "--name", "skip", "android:35"]);
    assert_eq!(code(&ok), 0, "{}", text(&ok.stderr));
    let inst: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_ne!(inst["serial"], "emulator-5554", "a busy port is skipped");
    drop(busy);

    // Name collision.
    let dup = f.run(&["run", "-d", "--name", "skip", "android:35"]);
    assert_eq!(code(&dup), 8);
    assert!(text(&dup.stderr).contains("already in use"));
}

#[test]
fn concurrent_creation_gets_distinct_ports_and_one_winner_per_name() {
    let _guard = serial();
    let f = Fake::new("concurrent", true);
    // Four different names at once: all succeed with distinct console ports.
    let children: Vec<_> = (0..4)
        .map(|i| {
            f.cmd(&[
                "run",
                "-d",
                "--json",
                "--name",
                &format!("c{i}"),
                "android:35",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
        })
        .collect();
    let mut serials = Vec::new();
    for c in children {
        let o = c.wait_with_output().unwrap();
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        serials.push(v["serial"].as_str().unwrap().to_string());
    }
    serials.sort();
    serials.dedup();
    assert_eq!(serials.len(), 4, "distinct ports: {serials:?}");
    assert_eq!(f.live_emulators().len(), 4);

    // The same name at once: exactly one wins.
    let children: Vec<_> = (0..3)
        .map(|_| {
            f.cmd(&["run", "-d", "--name", "same", "android:35"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let codes: Vec<i32> = children
        .into_iter()
        .map(|c| code(&c.wait_with_output().unwrap()))
        .collect();
    assert_eq!(
        codes.iter().filter(|c| **c == 0).count(),
        1,
        "exactly one winner: {codes:?}"
    );
    assert_eq!(
        codes.iter().filter(|c| **c == 8).count(),
        2,
        "the others conflict: {codes:?}"
    );
    assert_eq!(
        ps_json(&f).iter().filter(|i| i["name"] == "same").count(),
        1
    );

    // Stopping several instances at once works and leaves no emulators.
    let ids: Vec<String> = ps_json(&f)
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    let mut args = vec!["rm", "-f"];
    args.extend(ids.iter().map(String::as_str));
    assert_eq!(code(&f.run(&args)), 0);
    wait_until("all emulators to exit", || f.live_emulators().is_empty());
    assert!(ps_json(&f).is_empty());
}

#[test]
fn crashed_emulator_is_detected_and_a_missing_image_points_to_pull() {
    let _guard = serial();
    let f = Fake::new("recover", true);
    assert_eq!(
        code(&f.run(&["run", "-d", "--name", "victim", "android:35"])),
        0
    );
    let pid = f.live_emulators()[0];
    // Kill the emulator behind dorker's back: the next command must see CRASHED, not READY.
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    wait_until("the killed emulator to be gone", || {
        f.live_emulators().is_empty()
    });
    let ps = ps_json(&f);
    assert_eq!(ps[0]["status"], "CRASHED", "{ps:?}");
    assert_ne!(code(&f.run(&["exec", "victim", "ls"])), 0);
    assert_eq!(code(&f.run(&["rm", "victim"])), 0);

    // No matching system image: a dependency error that suggests `dorker pull`.
    let bare = Fake::new("noimage", false);
    let out = bare.run(&["run", "-d", "android:35"]);
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("dorker pull android:35"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn screenshot_waits_for_a_non_blank_frame_but_never_blocks_forever() {
    let _guard = serial();
    let f = Fake::new("blank", true);
    assert_eq!(code(&f.run(&["run", "-d", "--name", "s", "android:35"])), 0);
    let started = std::time::Instant::now();
    let ok = f.run(&["screenshot", "s", "-"]);
    assert!(ok.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        !text(&ok.stderr).contains("still blank"),
        "a real frame is captured at once: {}",
        text(&ok.stderr)
    );
    assert!(
        started.elapsed().as_secs() < 5,
        "no waiting when the screen already has content"
    );

    // A screen that stays blank: waits the full --wait, warns, and still returns the image.
    let started = std::time::Instant::now();
    let out = f
        .cmd(&["screenshot", "s", "-", "--wait", "2"])
        .env("FAKE_BLANK", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"),
        "the image is still returned"
    );
    assert!(
        text(&out.stderr).contains("still blank after 2s"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        started.elapsed().as_secs_f64() >= 2.0,
        "waited for the deadline"
    );

    // --wait 0 disables the check entirely.
    let started = std::time::Instant::now();
    let out = f
        .cmd(&["screenshot", "s", "-", "--wait", "0"])
        .env("FAKE_BLANK", "1")
        .output()
        .unwrap();
    assert!(out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(!text(&out.stderr).contains("still blank"));
    assert!(started.elapsed().as_secs_f64() < 2.0);

    // A screen that fills in after a moment: returns as soon as it does, with no warning.
    let flag = f.root.join("blank.flag");
    std::fs::write(&flag, b"").unwrap();
    let flag2 = flag.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let _ = std::fs::remove_file(flag2);
    });
    let started = std::time::Instant::now();
    let out = f
        .cmd(&["screenshot", "s", "-", "--wait", "8"])
        .env("FAKE_BLANK_FILE", &flag)
        .output()
        .unwrap();
    t.join().unwrap();
    assert!(out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        !text(&out.stderr).contains("still blank"),
        "{}",
        text(&out.stderr)
    );
    let secs = started.elapsed().as_secs_f64();
    assert!(
        (1.0..6.0).contains(&secs),
        "returned once the frame filled in: {secs}s"
    );
}

// ---------- dorker pull against stub package tools ----------

const ANDROID_CLI: &str = r#"#!/bin/sh
# Stub of `android --sdk=ROOT sdk install PACKAGE`. Real tools exit 0 even for unknown packages.
root=${1#--sdk=}
if [ "$2" = "sdk" ] && [ "$3" = "list" ]; then
  # `android sdk list --all <pattern>`: print a canned repository listing if the test gave one.
  [ -n "$FAKE_LIST_FILE" ] && [ -f "$FAKE_LIST_FILE" ] && { echo "Available packages:"; cat "$FAKE_LIST_FILE"; exit 0; }
  exit 2
fi
[ "$2" = "sdk" ] && [ "$3" = "install" ] || { echo "unexpected args: $*" >&2; exit 2; }
pkg=$4
echo "$*" > "$FAKE_PIDDIR/android-args.txt"
if [ -n "$FAKE_PULL_NOOP" ]; then
  echo "Package $(echo "$pkg" | tr ';' '/') not found."
  exit 0
fi
dir="$root/$(echo "$pkg" | tr ';' '/')"
mkdir -p "$dir" && echo x > "$dir/system.img"
printf '<localPackage><revision><major>1</major></revision></localPackage>' > "$dir/package.xml"
"#;

const SDKMANAGER: &str = r#"#!/bin/sh
# Stub of the legacy `sdkmanager --sdk_root=ROOT --install PACKAGE`.
root=${1#--sdk_root=}
[ "$2" = "--install" ] || { echo "unexpected args: $*" >&2; exit 2; }
pkg=$3
echo "$*" > "$FAKE_PIDDIR/sdkmanager-args.txt"
dir="$root/$(echo "$pkg" | tr ';' '/')"
mkdir -p "$dir" && echo x > "$dir/system.img"
"#;

fn host_abi() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64-v8a"
    } else {
        "x86_64"
    }
}

#[test]
fn pull_installs_with_the_android_cli_and_verifies_the_result() {
    let _guard = serial();
    let f = Fake::new("pull-android", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    write_exec(
        &f.sdk.join("cmdline-tools/latest/bin/sdkmanager"),
        SDKMANAGER,
    );

    let out = f.run(&["pull", "android:35"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("android sdk install"),
        "names the tool it used: {}",
        text(&out.stderr)
    );
    // Google's CLI accepts the SDK licence without asking, so dorker must say so first.
    assert!(
        text(&out.stderr).contains("accepts the Android SDK licences on your behalf"),
        "{}",
        text(&out.stderr)
    );
    // The new CLI was used, with the SDK root and the SDK package id; the deprecated tool was not.
    let args = std::fs::read_to_string(f.piddir.join("android-args.txt")).unwrap();
    assert!(
        args.contains(&format!(
            "sdk install system-images;android-35;google_apis;{}",
            host_abi()
        )),
        "{args}"
    );
    assert!(
        args.contains(&format!("--sdk={}", f.sdk.display())),
        "{args}"
    );
    assert!(
        !f.piddir.join("sdkmanager-args.txt").exists(),
        "sdkmanager must not be used when `android` exists"
    );

    // The image is now visible, so a second pull needs no tool at all.
    let again = f.run(&["pull", "android:35"]);
    assert_eq!(code(&again), 0);
    assert!(
        text(&again.stdout).contains("already installed"),
        "{}",
        text(&again.stdout)
    );
}

#[test]
fn pull_does_not_trust_a_tool_that_exits_zero_without_installing() {
    let _guard = serial();
    let f = Fake::new("pull-noop", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let out = f
        .cmd(&["pull", "android:99"])
        .env("FAKE_PULL_NOOP", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("is not installed after"), "{err}");
    assert!(
        err.contains("dorker versions"),
        "points at the command that lists what exists: {err}"
    );
    assert!(
        !err.contains("sdkmanager"),
        "no advice to use the deprecated tool: {err}"
    );
}

#[test]
fn pull_falls_back_to_sdkmanager_on_older_command_line_tools() {
    let _guard = serial();
    let f = Fake::new("pull-legacy", false);
    write_exec(
        &f.sdk.join("cmdline-tools/latest/bin/sdkmanager"),
        SDKMANAGER,
    );
    let out = f.run(&["pull", "android:35"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("sdkmanager"),
        "{}",
        text(&out.stderr)
    );
    let args = std::fs::read_to_string(f.piddir.join("sdkmanager-args.txt")).unwrap();
    assert!(
        args.contains("--install system-images;android-35;google_apis;"),
        "{args}"
    );
}

#[test]
fn pull_without_any_package_tool_explains_how_to_get_one() {
    let _guard = serial();
    let f = Fake::new("pull-none", false);
    let out = f.run(&["pull", "android:35"]);
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("android-commandlinetools"), "{err}");
    assert!(err.contains("`android` under"), "{err}");
    assert!(err.contains("or on PATH, and `sdkmanager`"), "{err}");
}

#[test]
fn missing_image_errors_recommend_dorker_pull_and_the_new_cli() {
    let _guard = serial();
    let bare = Fake::new("hint", false);
    let out = bare.run(&["run", "-d", "android:35"]);
    assert_eq!(code(&out), 3);
    let err = text(&out.stderr);
    assert!(err.contains("dorker pull android:35"), "{err}");
    assert!(err.contains("android sdk install"), "{err}");
    assert!(!err.contains("sdkmanager"), "{err}");
}

#[test]
fn pull_stays_quiet_about_the_licence_once_it_has_been_accepted() {
    let _guard = serial();
    let f = Fake::new("pull-licensed", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    std::fs::create_dir_all(f.sdk.join("licenses")).unwrap();
    std::fs::write(
        f.sdk.join("licenses/android-sdk-license"),
        b"accepted-earlier",
    )
    .unwrap();
    let out = f.run(&["pull", "android:35"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("on your behalf"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn legacy_sdkmanager_is_not_given_the_licence_notice() {
    let _guard = serial();
    let f = Fake::new("pull-legacy-lic", false);
    write_exec(
        &f.sdk.join("cmdline-tools/latest/bin/sdkmanager"),
        SDKMANAGER,
    );
    let out = f.run(&["pull", "android:35"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("on your behalf"),
        "the legacy tool prompts for licences itself"
    );
}

/// A repository listing in the format `android sdk list --all` prints, for the host ABI and the
/// other one, with the API 37 naming that broke `dorker pull` (android-37.0, ps16k flavours).
fn repo_listing(f: &Fake) -> PathBuf {
    let other = if host_abi() == "arm64-v8a" {
        "x86_64"
    } else {
        "arm64-v8a"
    };
    let mut text = String::new();
    for (path, desc) in [
        ("android-37.0/google_apis", "Google APIs"),
        ("android-37.0/google_apis_playstore", "Google Play"),
        ("android-37.0/google_atd", "Google APIs ATD"),
        (
            "android-37.1/google_apis_ps16k",
            "16 KB Page Size Google APIs",
        ),
        ("android-37.2-beta1/google_apis_ps16k", "16 KB beta"),
        ("android-CANARY/google_apis_ps16k", "canary"),
        ("android-38.1/google_apis_ps16k", "16 KB only"),
    ] {
        for abi in [host_abi(), other] {
            text.push_str(&format!(
                "  system-images/{path}/{abi}      8.0.0      {desc} System Image\n"
            ));
        }
    }
    let file = f.root.join("repo-listing.txt");
    std::fs::write(&file, text).unwrap();
    file
}

#[test]
fn pull_installs_the_published_package_name_not_a_guessed_one() {
    let _guard = serial();
    let f = Fake::new("pull-discover", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);

    // android:37 used to look for `android-37`, which is not published (it is `android-37.0`).
    let out = f
        .cmd(&["pull", "android:37"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let abi = host_abi();
    assert!(
        text(&out.stderr).contains(&format!(
            "android:37 is published as system-images/android-37.0/google_apis/{abi}"
        )),
        "{}",
        text(&out.stderr)
    );
    let args = std::fs::read_to_string(f.piddir.join("android-args.txt")).unwrap();
    assert!(
        args.contains(&format!(
            "sdk install system-images;android-37.0;google_apis;{abi}"
        )),
        "{args}"
    );

    // ...and the installed image is then what `run android:37` uses.
    let run = f.run(&["run", "-d", "--json", "android:37"]);
    assert_eq!(code(&run), 0, "{}", text(&run.stderr));
    assert_eq!(
        code(&f.run(&["pull", "android:37"])),
        0,
        "a second pull is a no-op"
    );
}

#[test]
fn pull_picks_a_16kb_flavour_when_that_is_all_a_release_publishes() {
    let _guard = serial();
    let f = Fake::new("pull-ps16k", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let out = f
        .cmd(&["pull", "android:37.1"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let args = std::fs::read_to_string(f.piddir.join("android-args.txt")).unwrap();
    assert!(
        args.contains(&format!(
            "system-images;android-37.1;google_apis_ps16k;{}",
            host_abi()
        )),
        "{args}"
    );
    // A release with no .0 image: the only stable one is used (38.1 here).
    let out = f
        .cmd(&["pull", "android:38"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr)
            .contains("android:38 is published as system-images/android-38.1/google_apis_ps16k"),
        "{}",
        text(&out.stderr)
    );
    // Preview releases are never chosen: 37.2 is only published as a beta.
    let out = f
        .cmd(&["pull", "android:37.2"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("publishes no stable system image for android:37.2"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn pull_lists_what_exists_when_nothing_matches() {
    let _guard = serial();
    let f = Fake::new("pull-unavailable", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);

    let out = f
        .cmd(&["pull", "android:37-nonexistent"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("no system image matches android:37-nonexistent"),
        "{err}"
    );
    assert!(
        err.contains("android:37.0-google_apis "),
        "lists the real references: {err}"
    );
    assert!(err.contains("android:37.1-google_apis_ps16k"), "{err}");
    assert!(
        err.contains("Try: dorker pull android:37.0-google_apis"),
        "suggests the best one: {err}"
    );
    assert!(
        !err.contains("beta") && !err.contains("CANARY"),
        "previews are not offered: {err}"
    );
    assert!(
        !std::fs::exists(f.piddir.join("android-args.txt")).unwrap(),
        "nothing was installed"
    );

    // An API the repository does not publish at all.
    let out = f
        .cmd(&["pull", "android:99"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 3);
    assert!(
        text(&out.stderr).contains("publishes no stable system image for android:99"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn interactive_launcher_reuses_running_instances_and_cached_images_offline() {
    use std::io::Write;
    use std::process::Stdio;
    let _guard = serial();
    let f = Fake::new("interactive", true);
    let base = f.sdk.join("system-images/android-35");
    std::fs::rename(base.join("google_apis"), base.join("google_apis_playstore")).unwrap();
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(f.root.join("app.xapk")).unwrap());
    zip.start_file("base.apk", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"apk").unwrap();
    zip.finish().unwrap();
    write_exec(
        &f.root.join("apkeep"),
        r#"#!/bin/sh
set -eu
[ ! -f offline ] || exit 1
if [ "$7" = -l ]; then
  echo '| 17.9.123-release, 18.1.444-release'
else
  echo "$2" >> downloads
  cp app.xapk "$7/$2.xapk"
fi
"#,
    );
    let run = |args: &[&str], answers: &[u8]| {
        let mut child = f
            .cmd(args)
            .current_dir(&f.root)
            .env("PATH", format!("{}:{}", f.root.display(), host_path()))
            .env("FAKE_LIST_FILE", &listing)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(answers).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(code(&out), 0, "{}", text(&out.stderr));
        out
    };
    let cancel = run(&["i"], b"android:35-playstore\n\n");
    assert!(!f.root.join("downloads").exists());
    let menu = text(&cancel.stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        menu.contains("android:37.0-playstore [not downloaded]"),
        "{menu}"
    );
    assert!(menu.contains("android:35-playstore [downloaded]"));
    assert!(menu.contains("18.1.444-release [not downloaded]"));
    let pair = b"android:35-playstore\n17.9.123-release\n";
    let first = run(&["i"], pair);
    assert!(text(&first.stderr).contains("Built image"));
    assert!(
        text(&first.stderr)
            .lines()
            .any(|line| line.trim_start().starts_with("ADB ") && line.contains("emulator-"))
    );
    assert!(text(&first.stderr).contains("dorker stop api35-aa17.9"));
    let cfg = f
        .home
        .join("instances")
        .join(text(&first.stdout).trim())
        .join("avd/dorker.avd/config.ini");
    let config = std::fs::read_to_string(cfg).unwrap();
    assert!(config.contains("AvdId=dorker\n"));
    assert!(config.contains("avd.ini.displayname=api35-aa17.9\n"));
    let device = f.run(&[
        "adb",
        "api35-aa17.9",
        "shell",
        "settings",
        "get",
        "global",
        "device_name",
    ]);
    assert_eq!(text(&device.stdout).trim(), "api35-aa17.9");
    let row = &ps_json(&f)[0];
    assert_eq!(row["android"], "35");
    assert_eq!(row["android_auto"], "17.9.123");
    let ps = text(&f.run(&["ps"]).stdout);
    let fields: Vec<_> = ps.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(fields[1], "api35-aa17.9");
    assert_eq!(fields[4], row["serial"]);
    assert_eq!(&fields[5..], &["35", "17.9.123"]);
    assert_eq!(
        std::fs::read(f.home.join("interactive/last")).unwrap(),
        pair
    );
    assert_eq!(
        std::fs::read_to_string(f.root.join("downloads")).unwrap(),
        "com.google.android.projection.gearhead@17.9.123-release\n"
    );
    assert!(!f.root.join("Dorkerfile").exists());
    std::fs::write(f.root.join("offline"), "").unwrap();
    let again = run(&["i"], pair);
    assert!(text(&again.stderr).contains("[running]"));
    assert!(text(&again.stderr).contains("Already running"));
    assert!(!first.stdout.is_empty());
    assert_eq!(again.stdout, first.stdout);
    assert_eq!(ps_json(&f).len(), 1);

    let stop = f.run(&["stop", text(&first.stdout).trim()]);
    assert_eq!(code(&stop), 0, "{}", text(&stop.stderr));
    let cached = run(&["i"], pair);
    assert!(text(&cached.stderr).contains("[ready to launch]"));
    assert!(text(&cached.stderr).contains("Using cached image"));
    assert_ne!(cached.stdout, first.stdout);

    let rebuilt = run(&["i", "--rebuild"], pair);
    assert!(text(&rebuilt.stderr).contains("Built image"));
    assert_ne!(rebuilt.stdout, cached.stdout);
    assert!(text(&rebuilt.stderr).contains("api35-aa17.9-2 is ready"));
    assert_eq!(ps_json(&f).len(), 2);
    let named = run(&["i", "--name", "dashboard"], pair);
    assert!(text(&named.stderr).contains("dashboard is ready"));
    assert_eq!(
        run(&["i", "--name", "dashboard"], pair).stdout,
        named.stdout
    );
    assert_eq!(ps_json(&f).len(), 3);
    assert_eq!(
        std::fs::read_to_string(f.root.join("downloads"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Changing the SDK revision invalidates the combination even while the old one runs.
    std::fs::write(
        base.join(format!("google_apis_playstore/{}/package.xml", host_abi())),
        "<localPackage><revision><major>2</major></revision></localPackage>",
    )
    .unwrap();
    let changed = run(&["i"], b"android:35-playstore\n\n");
    let menu = text(&changed.stderr);
    assert!(
        !menu.contains("[running]") && !menu.contains("[ready to launch]"),
        "{menu}"
    );
    assert_eq!(
        std::fs::read(f.home.join("interactive/last")).unwrap(),
        pair
    );
}

#[test]
fn versions_lists_published_and_installed_versions() {
    let _guard = serial();
    let f = Fake::new("versions", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let run = |args: &[&str]| {
        f.cmd(args)
            .env("FAKE_LIST_FILE", &listing)
            .output()
            .unwrap()
    };

    // Nothing installed yet: every release is "available", and the table is on stdout only.
    let out = run(&["versions"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let table = text(&out.stdout);
    assert!(table.starts_with("USE "), "{table}");
    assert!(
        table.contains("android:38.1")
            && table.contains("android:37.1")
            && table.contains("android:37 "),
        "{table}"
    );
    assert!(
        !table.contains("beta") && !table.contains("CANARY") && !table.contains("37.2"),
        "previews are hidden: {table}"
    );
    assert!(!table.contains("installed "), "{table}");
    assert!(
        text(&out.stderr).contains("Reading Google's SDK repository"),
        "progress goes to stderr"
    );
    assert!(!table.contains("Reading Google"), "{table}");
    let row37 = table
        .lines()
        .find(|l| l.starts_with("android:37 "))
        .unwrap();
    assert!(row37.contains("google_apis,"), "{row37}");

    // After pulling, that release is marked installed, with the flavour starred.
    assert_eq!(code(&run(&["pull", "android:37"])), 0);
    let out = run(&["versions", "37"]);
    let table = text(&out.stdout);
    assert!(
        table.lines().any(|l| l.starts_with("android:37 ")
            && l.contains("installed")
            && l.contains("google_apis*")),
        "{table}"
    );
    assert!(
        table
            .lines()
            .any(|l| l.starts_with("android:37.1") && l.contains("available")),
        "{table}"
    );
    assert!(
        !table.contains("android:38"),
        "an API filter narrows the table: {table}"
    );

    // JSON: machine-readable, never styled, with the command to run.
    let out = f
        .cmd(&["versions", "--json"])
        .env("FAKE_LIST_FILE", &listing)
        .env("CLICOLOR_FORCE", "1")
        .output()
        .unwrap();
    assert!(!text(&out.stdout).contains('\x1b'));
    assert!(
        !text(&out.stderr).contains("Reading Google"),
        "no progress chatter in JSON mode"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["repository_read"], true);
    assert_eq!(v["abi"], host_abi());
    let r37 = v["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["use"] == "android:37")
        .unwrap();
    assert_eq!(r37["installed"], true);
    assert_eq!(r37["pull"], "dorker pull android:37");
    assert!(
        r37["flavours"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "google_apis" && x["installed"] == true)
    );
}

#[test]
fn versions_still_works_when_the_repository_cannot_be_read() {
    let _guard = serial();
    let f = Fake::new("versions-offline", true); // the fake SDK has android-35 installed
    // No FAKE_LIST_FILE: the stub's `sdk list` fails, like an offline machine.
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let out = f.run(&["versions"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let table = text(&out.stdout);
    assert!(
        table
            .lines()
            .any(|l| l.starts_with("android:35") && l.contains("installed")),
        "{table}"
    );
    assert!(table.contains("only installed images are shown"), "{table}");
    assert!(
        table.contains("sdk list` failed"),
        "the note says why: {table}"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&f.run(&["versions", "--json"]).stdout).unwrap();
    assert_eq!(json["repository_read"], false);

    std::fs::remove_file(f.sdk.join("cmdline-tools/latest/bin/android")).unwrap();
    let table = text(&f.run(&["versions"]).stdout);
    assert!(
        table.contains("no `android` CLI under") && table.contains("or on PATH"),
        "a missing CLI is named as the cause: {table}"
    );
}

#[test]
fn versions_reads_the_repository_with_an_android_cli_on_path() {
    let _guard = serial();
    let f = Fake::new("versions-path-cli", false);
    // Google's standalone `android` CLI lives outside the SDK's cmdline-tools.
    write_exec(&f.root.join("bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let out = f
        .cmd(&["versions"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let table = text(&out.stdout);
    assert!(table.contains("android:37 "), "{table}");
    assert!(!table.contains("only installed images"), "{table}");
}

#[test]
fn pull_errors_point_at_dorker_versions() {
    let _guard = serial();
    let f = Fake::new("pull-hint-versions", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let out = f
        .cmd(&["pull", "android:37-nonexistent"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert!(
        text(&out.stderr).contains("dorker versions"),
        "{}",
        text(&out.stderr)
    );
    let out = f
        .cmd(&["pull", "android:99"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert!(
        text(&out.stderr).contains("dorker versions"),
        "{}",
        text(&out.stderr)
    );
}

// ---------- automatic pulling of a missing system image ----------

#[test]
fn run_installs_a_missing_image_only_when_told_to() {
    let _guard = serial();
    let f = Fake::new("autopull-run", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let with = |args: &[&str], env: &[(&str, &str)]| {
        let mut c = f.cmd(args);
        c.env("FAKE_LIST_FILE", &listing);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    };

    // Not a terminal (CI, scripts, agents): fail as before, and say how to opt in. Nothing is
    // downloaded or licence-accepted behind the user's back.
    let out = with(&["run", "-d", "android:37"], &[]);
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("dorker pull android:37"), "{err}");
    assert!(
        err.contains("--pull") && err.contains("DORKER_PULL=1"),
        "{err}"
    );
    assert!(
        !f.piddir.join("android-args.txt").exists(),
        "nothing was installed"
    );

    // --pull: install it, then carry on and start the instance.
    let out = with(
        &[
            "run",
            "-d",
            "--pull",
            "--json",
            "--name",
            "p1",
            "android:37",
        ],
        &[],
    );
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let inst: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(inst["status"], "READY");
    let args = std::fs::read_to_string(f.piddir.join("android-args.txt")).unwrap();
    assert!(
        args.contains(&format!(
            "sdk install system-images;android-37.0;google_apis;{}",
            host_abi()
        )),
        "{args}"
    );
    assert!(
        text(&out.stderr).contains("accepts the Android SDK licences on your behalf"),
        "the licence is still announced"
    );

    // Once installed, no flag is needed.
    let out = with(&["run", "-d", "--name", "p2", "android:37"], &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
}

#[test]
fn the_environment_variable_turns_on_pulling_for_scripts() {
    let _guard = serial();
    let f = Fake::new("autopull-env", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let out = f
        .cmd(&["run", "-d", "--name", "e1", "android:37"])
        .env("FAKE_LIST_FILE", &listing)
        .env("DORKER_PULL", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    // DORKER_PULL=0 is off.
    let f2 = Fake::new("autopull-env0", false);
    write_exec(
        &f2.sdk.join("cmdline-tools/latest/bin/android"),
        ANDROID_CLI,
    );
    let listing2 = repo_listing(&f2);
    let out = f2
        .cmd(&["run", "-d", "android:37"])
        .env("FAKE_LIST_FILE", &listing2)
        .env("DORKER_PULL", "0")
        .output()
        .unwrap();
    assert_eq!(code(&out), 3);
}

#[test]
fn build_pulls_the_dorkerfiles_missing_base_image_with_the_flag() {
    let _guard = serial();
    let f = Fake::new("autopull-build", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let ctx = f.root.join("ctx");
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:37\n").unwrap();
    let ctx_s = ctx.to_str().unwrap();

    // Without the flag the build stops before doing anything, with the hint.
    let out = f
        .cmd(&["build", "-t", "t:1", ctx_s])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("--pull"),
        "{}",
        text(&out.stderr)
    );
    assert!(!f.piddir.join("android-args.txt").exists());

    // With it: the base image is installed, then the whole build runs against the fake emulator.
    let out = f
        .cmd(&["build", "-t", "t:1", "--pull", ctx_s])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let args = std::fs::read_to_string(f.piddir.join("android-args.txt")).unwrap();
    assert!(
        args.contains("system-images;android-37.0;google_apis;"),
        "{args}"
    );
    let images = text(&f.run(&["images"]).stdout);
    assert!(images.contains("t "), "{images}");
    assert!(f.live_emulators().is_empty(), "the build instance is gone");
}

#[test]
fn a_pull_that_cannot_succeed_still_reports_what_exists() {
    let _guard = serial();
    let f = Fake::new("autopull-unavailable", false);
    write_exec(&f.sdk.join("cmdline-tools/latest/bin/android"), ANDROID_CLI);
    let listing = repo_listing(&f);
    let out = f
        .cmd(&["run", "-d", "--pull", "android:99"])
        .env("FAKE_LIST_FILE", &listing)
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("dorker versions"),
        "{}",
        text(&out.stderr)
    );
}

// ---------- `dorker run` with no image: build and run the Dorkerfile here ----------

#[test]
fn run_without_an_image_builds_and_runs_the_dorkerfile_in_this_folder() {
    let _guard = serial();
    let f = Fake::new("run-dorkerfile", true);
    let ctx = f.root.join("proj");
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:35\n").unwrap();
    let in_ctx = |args: &[&str]| f.cmd(args).current_dir(&ctx).output().unwrap();

    // First run: builds the image, then starts an instance of it.
    let out = in_ctx(&["run", "-d", "--json", "--name", "one"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let inst: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is only the JSON");
    assert_eq!(inst["status"], "READY");
    assert!(
        text(&out.stderr).contains("Built image"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        text(&out.stderr).contains("Running image"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        ctx.join("Dorkerfile.lock").is_file(),
        "it is a normal build, so the lockfile is written"
    );
    let image_id = inst["image"].as_str().unwrap().to_string();
    assert_eq!(image_id.len(), 12, "{inst}");

    // Second run: nothing changed, so the build is a cache hit and the same image is used.
    let out = in_ctx(&["run", "-d", "--json", "--name", "two"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("Using cached image"),
        "{}",
        text(&out.stderr)
    );
    let second: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(second["image"], image_id.as_str());
    assert_eq!(
        f.live_emulators().len(),
        2,
        "two isolated instances of one image"
    );

    // Edit the Dorkerfile: `run` now starts the *current* configuration (a new image).
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:35\nMEMORY 3GB\n").unwrap();
    let out = in_ctx(&["run", "-d", "--json", "--name", "three"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let third: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(
        third["image"],
        image_id.as_str(),
        "a changed Dorkerfile means a new image"
    );
    assert_eq!(third["memory_mb"], 3072, "the new setting is what runs");
    assert_eq!(second["memory_mb"], 2048);

    // -f points at a Dorkerfile elsewhere; relative paths inside it resolve next to that file.
    let other = f.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("Custom.dorker"), "FROM android:35\nCPUS 1\n").unwrap();
    let out = f
        .cmd(&[
            "run",
            "-d",
            "--json",
            "--name",
            "four",
            "-f",
            other.join("Custom.dorker").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["cpus"],
        1
    );
}

#[test]
fn run_without_an_image_explains_missing_or_broken_dorkerfiles() {
    let _guard = serial();
    let f = Fake::new("run-dorkerfile-errors", true);
    let empty = f.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();

    let out = f.cmd(&["run", "-d"]).current_dir(&empty).output().unwrap();
    assert_eq!(code(&out), 2, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("no image given and no Dorkerfile"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        text(&out.stderr).contains("dorker run android:35"),
        "{}",
        text(&out.stderr)
    );

    // A broken Dorkerfile reports its position, exactly like `dorker build`.
    std::fs::write(empty.join("Dorkerfile"), "FROM android:35\nMEM 2GB\n").unwrap();
    let out = f.cmd(&["run", "-d"]).current_dir(&empty).output().unwrap();
    assert_eq!(code(&out), 2);
    assert!(
        text(&out.stderr).starts_with("Dorkerfile:2:1"),
        "{}",
        text(&out.stderr)
    );
    assert!(f.live_emulators().is_empty(), "nothing was started");

    // An image and -f together are ambiguous.
    let out = f
        .cmd(&["run", "-d", "android:35", "-f", "Dorkerfile"])
        .current_dir(&empty)
        .output()
        .unwrap();
    assert_eq!(code(&out), 2, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("only applies when no image is given"),
        "{}",
        text(&out.stderr)
    );

    // A build failure inside `run` keeps build's exit code (here: missing system image).
    let bare = Fake::new("run-dorkerfile-noimage", false);
    std::fs::create_dir_all(bare.root.join("p")).unwrap();
    std::fs::write(bare.root.join("p/Dorkerfile"), "FROM android:35\n").unwrap();
    let out = bare
        .cmd(&["run", "-d"])
        .current_dir(bare.root.join("p"))
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("--pull"),
        "{}",
        text(&out.stderr)
    );
}

// ---------- dorker prune ----------

/// Build an image from `FROM android:35` with the given extra lines; returns its id.
fn build_image(f: &Fake, name: &str, extra: &str, tag: Option<&str>) -> String {
    let ctx = f.root.join(format!("ctx-{name}"));
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("Dorkerfile"), format!("FROM android:35\n{extra}")).unwrap();
    let mut args = vec!["build"];
    if let Some(t) = tag {
        args.extend(["-t", t]);
    }
    args.push(ctx.to_str().unwrap());
    let out = f.run(&args);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    text(&out.stdout).trim().to_string()
}

fn image_ids(f: &Fake) -> Vec<String> {
    let v: serde_json::Value =
        serde_json::from_slice(&f.run(&["images", "--json"]).stdout).unwrap();
    let mut ids: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// Make an image look like it was last used `secs_ago` seconds ago.
fn age_image(f: &Fake, id: &str, secs_ago: u64) {
    let path = f.home.join("images").join(id).join("image.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    v["last_used"] = serde_json::json!(now - secs_ago);
    v["created_at"] = serde_json::json!(now - secs_ago - 10);
    std::fs::write(path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

#[test]
fn prune_removes_only_what_is_unused_and_never_deletes_without_confirmation() {
    let _guard = serial();
    let f = Fake::new("prune", true);
    let keep_tagged = build_image(&f, "a", "MEMORY 2GB\n", Some("keep:1"));
    let unused_b = build_image(&f, "b", "MEMORY 3GB\n", None);
    let in_use = build_image(&f, "c", "MEMORY 4GB\n", None);
    let unused_d = build_image(&f, "d", "MEMORY 5GB\n", None);
    assert_eq!(image_ids(&f).len(), 4);
    assert_eq!(code(&f.run(&["run", "-d", "--name", "u", &in_use])), 0);

    // Not a terminal and no --yes: refuse, and delete nothing.
    let out = f.run(&["prune"]);
    assert_eq!(code(&out), 2, "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("--yes"), "{}", text(&out.stderr));
    assert_eq!(image_ids(&f).len(), 4, "nothing was removed");

    // --dry-run lists exactly the untagged, unused images and removes nothing.
    let out = f.run(&["prune", "--dry-run"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let plan = text(&out.stdout);
    assert!(
        plan.contains(&unused_b) && plan.contains(&unused_d),
        "{plan}"
    );
    assert!(
        !plan.contains(&keep_tagged) && !plan.contains(&in_use),
        "tagged and in-use images are not offered: {plan}"
    );
    assert!(
        plan.contains("Kept: 1 used by instances, 1 tagged"),
        "{plan}"
    );
    assert!(
        plan.contains("--instances"),
        "mentions what is not covered: {plan}"
    );
    assert_eq!(image_ids(&f).len(), 4);

    // --yes removes them. The instance that was made from an image keeps running.
    let out = f.run(&["prune", "--yes"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("Removed 2 image(s)"),
        "{}",
        text(&out.stdout)
    );
    let mut left = vec![keep_tagged.clone(), in_use.clone()];
    left.sort();
    assert_eq!(image_ids(&f), left);
    assert_eq!(f.live_emulators().len(), 1);
    assert!(
        text(&f.run(&["prune", "--yes"]).stdout).starts_with("Nothing to prune."),
        "nothing is left to remove by default"
    );

    // --all also removes the tagged image, but still never one an instance came from.
    let out = f.run(&["prune", "--all", "--yes"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(image_ids(&f), std::slice::from_ref(&in_use));
}

#[test]
fn prune_older_than_instances_json_and_incomplete_builds() {
    let _guard = serial();
    let f = Fake::new("prune-more", true);
    let old = build_image(&f, "old", "MEMORY 3GB\n", None);
    let fresh = build_image(&f, "fresh", "MEMORY 4GB\n", None);
    age_image(&f, &old, 10 * 86_400);

    // --older-than keeps the recently used image.
    let out = f.run(&["prune", "--older-than", "7d", "--yes"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(image_ids(&f), std::slice::from_ref(&fresh));
    assert_eq!(
        code(&f.run(&["prune", "--older-than", "soon"])),
        2,
        "a bad duration is a configuration error"
    );

    // JSON: machine-readable plan; refuses to delete unless told to.
    let _extra = build_image(&f, "extra", "MEMORY 5GB\n", None);
    assert_eq!(code(&f.run(&["prune", "--json"])), 2);
    let out = f.run(&["prune", "--json", "--dry-run"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is only JSON");
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["images"].as_array().unwrap().len(), 2);
    assert!(v["reclaimable_bytes"].as_u64().unwrap() > 0);
    assert_eq!(image_ids(&f).len(), 2, "a dry run removes nothing");

    // Instances: stopped ones go with --instances, running ones stay.
    assert_eq!(code(&f.run(&["run", "-d", "--name", "stays", &fresh])), 0);
    assert_eq!(code(&f.run(&["run", "-d", "--name", "goes", &fresh])), 0);
    assert_eq!(code(&f.run(&["stop", "goes"])), 0);
    wait_until("the stopped emulator to exit", || {
        f.live_emulators().len() == 1
    });
    let out = f.run(&["prune", "--instances", "--yes"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let names: Vec<String> = ps_json(&f)
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["stays"], "only the stopped instance was removed");
    assert_eq!(f.live_emulators().len(), 1);

    // Leftovers of an interrupted build are cleaned once they are not brand new.
    let partial = f.home.join("images").join(".deadbeef.partial");
    std::fs::create_dir_all(partial.join("avd")).unwrap();
    assert!(
        text(&f.run(&["prune", "--dry-run"]).stdout).contains("Nothing to prune")
            || !text(&f.run(&["prune", "--dry-run"]).stdout).contains("Incomplete"),
        "a fresh partial may be a build in progress"
    );
    let file = std::fs::File::open(&partial).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    let out = f.run(&["prune", "--yes"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(!partial.exists(), "the stale partial build was removed");
    assert_eq!(
        image_ids(&f),
        std::slice::from_ref(&fresh),
        "the default prune also removed the unused image; the one an instance came from stays"
    );
}

#[test]
fn ls_shows_images_instances_and_storage() {
    let _guard = serial();
    let f = Fake::new("ls", true);
    let tagged = build_image(&f, "a", "MEMORY 2GB\n", Some("app:latest"));
    let unused = build_image(&f, "b", "MEMORY 3GB\n", None);
    assert_eq!(code(&f.run(&["run", "-d", "--name", "web", &tagged])), 0);
    assert_eq!(code(&f.run(&["run", "-d", "--name", "web2", &tagged])), 0);

    let out = f.run(&["ls"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let table = text(&out.stdout);
    assert!(table.starts_with("IMAGES\n"), "{table}");
    let tagged_row = table.lines().find(|l| l.starts_with(&tagged)).unwrap();
    assert!(
        tagged_row.contains("app:latest") && tagged_row.contains("2 instances"),
        "{tagged_row}"
    );
    let unused_row = table.lines().find(|l| l.starts_with(&unused)).unwrap();
    assert!(
        unused_row.contains("<none>") && unused_row.trim_end().ends_with('-'),
        "{unused_row}"
    );
    assert!(
        table.contains("INSTANCES") && table.contains("web2") && table.contains("READY"),
        "{table}"
    );
    assert!(
        table.contains("STORAGE")
            && table.contains("1 unused")
            && table.contains("reclaimable with `dorker prune`"),
        "{table}"
    );
    assert!(
        table.contains("Android SDK system images (not managed by dorker): 1,"),
        "{table}"
    );

    // JSON: usage per image, storage totals, and the same reclaimable count prune would act on.
    let v: serde_json::Value =
        serde_json::from_slice(&f.run(&["ls", "--json"]).stdout).expect("stdout is only JSON");
    let img = v["images"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == tagged.as_str())
        .unwrap();
    assert_eq!(img["used_by_instances"], 2);
    assert_eq!(v["instances"].as_array().unwrap().len(), 2);
    assert_eq!(v["storage"]["reclaimable_images"], 1);
    let prune: serde_json::Value =
        serde_json::from_slice(&f.run(&["prune", "--json", "--dry-run"]).stdout).unwrap();
    assert_eq!(
        v["storage"]["reclaimable_bytes"], prune["reclaimable_bytes"],
        "ls and prune agree on what is reclaimable"
    );

    // `df` is an alias, and a stopped instance is reported as such.
    assert_eq!(code(&f.run(&["stop", "web2"])), 0);
    let out = f.run(&["df"]);
    assert!(
        text(&out.stdout)
            .lines()
            .any(|l| l.starts_with("web2-") || (l.contains("web2") && l.contains("STOPPED"))),
        "{}",
        text(&out.stdout)
    );
    // A killed emulator is shown as CRASHED, not READY (same reconciliation as `ps`).
    let pid = f.live_emulators()[0];
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    wait_until("the killed emulator to be gone", || {
        f.live_emulators().is_empty()
    });
    assert!(
        text(&f.run(&["ls"]).stdout)
            .lines()
            .any(|l| l.contains("web ") && l.contains("CRASHED")),
        "{}",
        text(&f.run(&["ls"]).stdout)
    );
}

#[test]
fn commit_saves_a_running_instance_as_a_new_image() {
    let _guard = serial();
    let f = Fake::new("commit", true);
    let base = build_image(&f, "a", "MEMORY 2GB\n", Some("app:latest"));
    assert_eq!(code(&f.run(&["run", "-d", "--name", "work", &base])), 0);
    // Something the instance wrote after it started.
    let avd_dir = std::fs::read_dir(f.home.join("instances"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path()
        .join("avd");
    std::fs::write(avd_dir.join("dorker.avd/userdata-marker"), b"kept").unwrap();

    let out = f.run(&["commit", "work", "-t", "app:signed-in", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is only JSON");
    let new_id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["tag"], "app:signed-in");
    assert_eq!(v["snapshot"], "committed");
    assert!(text(&out.stderr).contains("[4/4]"), "{}", text(&out.stderr));

    // The instance was stopped, not removed; the old image keeps its tag; the new one is tagged.
    assert_eq!(ps_json(&f)[0]["status"], "STOPPED");
    wait_until("emulator to exit", || f.live_emulators().is_empty());
    let images: serde_json::Value =
        serde_json::from_slice(&f.run(&["images", "--json"]).stdout).unwrap();
    let find = |id: &str| {
        images
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .unwrap_or_else(|| panic!("no image {id} in {images}"))
            .clone()
    };
    assert_eq!(find(&base)["tags"], serde_json::json!(["app:latest"]));
    assert_eq!(find(&new_id)["tags"], serde_json::json!(["app:signed-in"]));
    assert_eq!(find(&new_id)["snapshot"], "committed");
    // It carries the instance's files (and the snapshot), and no lock files.
    let image_avd = f.home.join("images").join(&new_id).join("avd/dorker.avd");
    assert_eq!(
        std::fs::read(image_avd.join("userdata-marker")).unwrap(),
        b"kept"
    );
    assert!(image_avd.join("snapshots/committed").is_dir());

    // A new instance from the committed image starts and sees that state.
    let run = f.run(&["run", "-d", "--json", "--name", "again", "app:signed-in"]);
    assert_eq!(code(&run), 0, "{}", text(&run.stderr));

    // Committing something that is not running fails with a clear message.
    let bad = f.run(&["commit", "work"]);
    assert_ne!(code(&bad), 0);
    assert!(
        text(&bad.stderr).contains("not READY"),
        "{}",
        text(&bad.stderr)
    );
    let missing = f.run(&["commit", "nope"]);
    assert_ne!(code(&missing), 0);
    assert!(text(&missing.stderr).contains("no such instance"));
    // A bad tag is rejected before anything is touched.
    let bad_tag = f.run(&["commit", "again", "-t", "Bad Tag"]);
    assert_ne!(code(&bad_tag), 0);
    assert_eq!(
        ps_json(&f)
            .iter()
            .filter(|i| i["status"] == "READY")
            .count(),
        1,
        "a rejected commit must leave the instance running"
    );
}

#[test]
fn provision_scripts_run_once_per_build_and_are_part_of_the_cache_key() {
    let _guard = serial();
    let f = Fake::new("provision", true);
    let ctx = f.root.join("ctx-prov");
    std::fs::create_dir_all(&ctx).unwrap();
    let log = f.root.join("prov.log");
    let script = ctx.join("setup.sh");
    let body = |extra: &str| {
        format!(
            "#!/bin/sh\necho \"$# $1 $ANDROID_SERIAL $DORKER_SERIAL $ADB $(pwd)\" >> {}\n{extra}",
            log.display()
        )
    };
    write_exec(&script, &body(""));
    std::fs::write(
        ctx.join("Dorkerfile"),
        "FROM android:35\nPROVISION ./setup.sh\n",
    )
    .unwrap();
    let build = |args: &[&str]| {
        let mut a = vec!["build"];
        a.extend(args);
        a.push(ctx.to_str().unwrap());
        f.run(&a)
    };
    let runs = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };

    // Host scripts run without an opt-in, even without a terminal.
    let first = build(&[]);
    assert_eq!(code(&first), 0, "{}", text(&first.stderr));
    assert_eq!(runs(), 1);
    let id = text(&first.stdout).trim().to_string();
    assert_eq!(
        id.len(),
        12,
        "stdout must be only the image id: {:?}",
        text(&first.stdout)
    );
    assert!(
        text(&first.stderr).contains("[2/2] Running ./setup.sh"),
        "{}",
        text(&first.stderr)
    );
    assert_eq!(runs(), 1);
    let line = std::fs::read_to_string(&log).unwrap();
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(parts[0], "1", "one argument: the serial");
    assert!(parts[1].starts_with("emulator-"), "{line}");
    assert_eq!(parts[1], parts[2]);
    assert_eq!(parts[1], parts[3]);
    assert!(parts[4].ends_with("platform-tools/adb"), "{line}");
    assert_eq!(
        std::fs::canonicalize(parts[5]).unwrap(),
        std::fs::canonicalize(&ctx).unwrap()
    );
    let lock = std::fs::read_to_string(ctx.join("Dorkerfile.lock")).unwrap();
    assert!(
        lock.contains("[[provision]]") && lock.contains("setup.sh"),
        "{lock}"
    );

    // Same inputs: a cache hit, and the script does not run again.
    let again = build(&[]);
    assert_eq!(text(&again.stdout).trim(), id);
    assert!(text(&again.stderr).contains("Using cached image"));
    assert_eq!(runs(), 1);

    // Changing the script is a different image.
    write_exec(&script, &body("# changed\n"));
    let changed = build(&[]);
    assert_eq!(code(&changed), 0, "{}", text(&changed.stderr));
    assert_ne!(text(&changed.stdout).trim(), id);
    assert_eq!(runs(), 2);

    // --no-cache runs it again for the same image.
    let forced = build(&["--no-cache"]);
    assert_eq!(code(&forced), 0, "{}", text(&forced.stderr));
    assert_eq!(text(&forced.stdout).trim(), text(&changed.stdout).trim());
    assert_eq!(runs(), 3);

    // `run` also builds a changed Dorkerfile without asking.
    write_exec(&script, &body("# run rebuild\n"));
    let run = f.run(&[
        "run",
        "-d",
        "-f",
        ctx.join("Dorkerfile").to_str().unwrap(),
        "--name",
        "provisioned",
    ]);
    assert_eq!(code(&run), 0, "{}", text(&run.stderr));
    assert_eq!(runs(), 4);
    assert_eq!(code(&f.run(&["rm", "-f", "provisioned"])), 0);

    // A failing script fails the build (exit 4) and publishes nothing new.
    let before = image_ids(&f);
    write_exec(&script, &body("exit 3\n"));
    let failed = build(&[]);
    assert_eq!(code(&failed), 4, "{}", text(&failed.stderr));
    assert!(
        text(&failed.stderr).contains("PROVISION script ./setup.sh failed"),
        "{}",
        text(&failed.stderr)
    );
    assert_eq!(image_ids(&f), before);
    wait_until("build emulator to exit", || f.live_emulators().is_empty());
    assert!(ps_json(&f).is_empty(), "no build instance is left behind");

    // Configuration errors: not executable, and a path outside the build context.
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
    let not_exec = build(&[]);
    assert_eq!(code(&not_exec), 2);
    assert!(
        text(&not_exec.stderr).contains("not executable"),
        "{}",
        text(&not_exec.stderr)
    );
    std::fs::write(
        ctx.join("Dorkerfile"),
        "FROM android:35\nPROVISION ../outside.sh\n",
    )
    .unwrap();
    std::fs::write(f.root.join("outside.sh"), "#!/bin/sh\n").unwrap();
    let escaped = build(&[]);
    assert_eq!(code(&escaped), 2);
    assert!(
        text(&escaped.stderr).contains("PROVISION path"),
        "{}",
        text(&escaped.stderr)
    );
}

#[test]
fn ps_keeps_columns_apart_for_long_image_and_instance_names() {
    let _guard = serial();
    let f = Fake::new("pswide", true);
    let image = "ghcr.io/some-org/android-37-gearhead-18:latest";
    build_image(&f, "wide", "", Some(image));
    let name = "a-generated-instance-name-12345";
    let run = f.run(&["run", "-d", "--name", name, image]);
    assert_eq!(code(&run), 0, "{}", text(&run.stderr));

    let ps = f.run(&["ps"]);
    let out = text(&ps.stdout);
    let row: Vec<&str> = out
        .lines()
        .find(|l| l.contains(name))
        .unwrap_or_else(|| panic!("no row for {name}: {out}"))
        .split_whitespace()
        .collect();
    assert_eq!(row.len(), 5, "{out}");
    assert_eq!(row[1], name);
    assert_eq!(row[2], image);
    assert_eq!(row[3], "READY");
    assert!(row[4].starts_with("emulator-"), "{out}");
    assert_eq!(code(&f.run(&["rm", "-f", name])), 0);
}

#[test]
fn stop_all_and_orphans_stop_what_dorker_started() {
    let _guard = serial();
    let f = Fake::new("stopall", true);
    // Orphan discovery scans the host, not just DORKER_HOME. Never let the test's
    // --yes target another checkout's emulator or a developer's live device.
    write_exec(
        &f.root.join("bin/ps"),
        r#"#!/bin/sh
if [ "$1" = -ax ]; then
  command -p ps "$@" | grep -F "$ANDROID_HOME/emulator/emulator"
else
  command -p ps "$@"
fi
"#,
    );
    for name in ["a", "b"] {
        assert_eq!(
            code(&f.run(&["run", "-d", "--name", name, "android:35"])),
            0
        );
    }
    assert_eq!(f.live_emulators().len(), 2);

    // `stop --all` stops every running instance and keeps their records.
    let out = f.run(&["stop", "--all"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let names: Vec<String> = text(&out.stdout).lines().map(String::from).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        text(&out.stderr).contains("Stopped 2 instance(s)"),
        "{}",
        text(&out.stderr)
    );
    wait_until("emulators to exit", || f.live_emulators().is_empty());
    assert!(ps_json(&f).iter().all(|i| i["status"] == "STOPPED"));
    // Nothing running: still fine.
    assert_eq!(code(&f.run(&["stop", "--all"])), 0);

    // With no instance and no flag, `stop` stops every running instance, like --all.
    assert_eq!(
        code(&f.run(&["run", "-d", "--name", "bare", "android:35"])),
        0
    );
    let bare = f.run(&["stop"]);
    assert_eq!(code(&bare), 0, "{}", text(&bare.stderr));
    assert_eq!(text(&bare.stdout).trim(), "bare");
    wait_until("emulators to exit", || f.live_emulators().is_empty());

    // An emulator whose instance record is gone is an orphan: reported, and only stopped
    // when asked (and confirmed).
    assert_eq!(code(&f.run(&["run", "-d", "--name", "c", "android:35"])), 0);
    let c = ps_json(&f)
        .into_iter()
        .find(|i| i["name"] == "c")
        .expect("c exists");
    std::fs::remove_dir_all(f.home.join("instances").join(c["id"].as_str().unwrap())).unwrap();
    let ps = f.run(&["ps"]);
    assert!(
        text(&ps.stderr).contains("dorker stop --orphans"),
        "{}",
        text(&ps.stderr)
    );
    let all = f.run(&["stop", "--all"]);
    assert_eq!(code(&all), 0);
    assert!(
        text(&all.stderr).contains("dorker stop --orphans"),
        "--all alone must point at --orphans, not kill them: {}",
        text(&all.stderr)
    );
    assert_eq!(
        f.live_emulators().len(),
        1,
        "an orphan is not stopped by --all"
    );

    // Without a terminal and without --yes it refuses to kill.
    let refused = f.run(&["stop", "--orphans"]);
    assert_ne!(code(&refused), 0);
    assert!(
        text(&refused.stderr).contains("--yes"),
        "{}",
        text(&refused.stderr)
    );
    assert_eq!(f.live_emulators().len(), 1);

    let listed: Vec<_> = text(&refused.stderr)
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("pid ")?
                .split_whitespace()
                .next()?
                .parse::<u32>()
                .ok()
        })
        .collect();
    assert_eq!(
        listed,
        f.live_emulators(),
        "unexpected orphan: refusing to signal it"
    );
    let done = f.run(&["stop", "--orphans", "--yes"]);
    assert_eq!(code(&done), 0, "{}", text(&done.stderr));
    wait_until("the orphan to exit", || f.live_emulators().is_empty());
    let none = f.run(&["stop", "--orphans", "--yes"]);
    assert!(
        text(&none.stderr).contains("No orphaned emulators"),
        "{}",
        text(&none.stderr)
    );
}

#[test]
fn the_config_gpu_is_the_default_for_a_dorkerfile_without_one() {
    let _guard = serial();
    let f = Fake::new("cfggpu", true);
    let cfg = f.root.join("test-config.toml");
    let ctx = f.root.join("ctx-gpu");
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:35\n").unwrap();
    let lock_gpu = |f: &Fake| {
        let out = f.run(&["build", ctx.to_str().unwrap()]);
        assert_eq!(code(&out), 0, "{}", text(&out.stderr));
        let lock = std::fs::read_to_string(ctx.join("Dorkerfile.lock")).unwrap();
        let id = text(&out.stdout).trim().to_string();
        (
            lock.lines()
                .find(|l| l.starts_with("gpu ="))
                .unwrap()
                .to_string(),
            id,
        )
    };
    std::fs::write(&cfg, "gpu = \"guest\"\n").unwrap();
    let (line, with_config) = lock_gpu(&f);
    assert_eq!(line, "gpu = \"guest\"");
    // The GPU mode is part of the image's identity, so another setting is another image.
    std::fs::write(&cfg, "gpu = \"off\"\n").unwrap();
    let (line, other) = lock_gpu(&f);
    assert_eq!(line, "gpu = \"off\"");
    assert_ne!(with_config, other);
    // A GPU line in the Dorkerfile still wins over the file.
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:35\nGPU host\n").unwrap();
    assert_eq!(lock_gpu(&f).0, "gpu = \"host\"");
}

#[test]
fn fetch_scripts_run_only_when_an_install_file_is_missing() {
    let _guard = serial();
    let f = Fake::new("fetch", true);
    let ctx = f.root.join("ctx-fetch");
    std::fs::create_dir_all(&ctx).unwrap();
    let log = f.root.join("fetch.log");
    let script = ctx.join("fetch.sh");
    let body = |extra: &str| format!("#!/bin/sh\necho ran >> {}\n{extra}", log.display());
    write_exec(&script, &body("printf apk > a.apk\n"));
    std::fs::write(
        ctx.join("Dorkerfile"),
        "FROM android:35\nINSTALL ./a.apk\nFETCH ./fetch.sh\n",
    )
    .unwrap();
    let build = || f.run(&["build", ctx.to_str().unwrap()]);
    let runs = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };

    // A missing file is fetched without an opt-in, even without a terminal.
    let ok = build();
    assert_eq!(code(&ok), 0, "{}", text(&ok.stderr));
    assert!(
        text(&ok.stderr).contains("Fetching missing files (./a.apk) with ./fetch.sh"),
        "{}",
        text(&ok.stderr)
    );
    assert_eq!(runs(), 1);
    assert!(ctx.join("a.apk").is_file());
    let id = text(&ok.stdout).trim().to_string();

    // The file is there now: no script runs, and the image is cached.
    let again = build();
    assert_eq!(code(&again), 0, "{}", text(&again.stderr));
    assert_eq!(text(&again.stdout).trim(), id);
    assert_eq!(runs(), 1);

    // Delete the file and it is fetched again without asking.
    std::fs::remove_file(ctx.join("a.apk")).unwrap();
    assert_eq!(code(&build()), 0);
    assert_eq!(runs(), 2);

    // A script that does not make the file is an error that says so.
    std::fs::remove_file(ctx.join("a.apk")).unwrap();
    write_exec(&script, &body(""));
    let lazy = build();
    assert_eq!(code(&lazy), 2);
    assert!(
        text(&lazy.stderr).contains("still missing: ./a.apk"),
        "{}",
        text(&lazy.stderr)
    );
    // A failing script fails the build (exit 4).
    write_exec(&script, &body("exit 3\n"));
    let failed = build();
    assert_eq!(code(&failed), 4, "{}", text(&failed.stderr));
    assert!(
        text(&failed.stderr).contains("FETCH script ./fetch.sh failed"),
        "{}",
        text(&failed.stderr)
    );
    // Without FETCH a missing file is the usual error.
    std::fs::write(ctx.join("Dorkerfile"), "FROM android:35\nINSTALL ./a.apk\n").unwrap();
    let plain = build();
    assert_ne!(code(&plain), 0);
    assert!(
        text(&plain.stderr).contains("INSTALL path not found"),
        "{}",
        text(&plain.stderr)
    );
    // A script that is not executable is a configuration error.
    std::fs::write(
        ctx.join("Dorkerfile"),
        "FROM android:35\nINSTALL ./a.apk\nFETCH ./fetch.sh\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
    let not_exec = build();
    assert_eq!(code(&not_exec), 2);
    assert!(
        text(&not_exec.stderr).contains("not executable"),
        "{}",
        text(&not_exec.stderr)
    );
}

#[test]
fn fetch_always_runs_every_build_and_rebuilds_only_when_files_change() {
    let _guard = serial();
    let f = Fake::new("fetch-always", true);
    let ctx = f.root.join("ctx-fetch-always");
    std::fs::create_dir_all(&ctx).unwrap();
    let log = f.root.join("fetch-always.log");
    // The script writes whatever `pin` says, like a fetch that follows a pinned version.
    write_exec(
        &ctx.join("fetch.sh"),
        &format!(
            "#!/bin/sh\necho ran >> {}\ncat pin > a.apk\n",
            log.display()
        ),
    );
    std::fs::write(ctx.join("pin"), "v1").unwrap();
    std::fs::write(
        ctx.join("Dorkerfile"),
        "FROM android:35\nINSTALL ./a.apk\nFETCH --always ./fetch.sh\n",
    )
    .unwrap();
    let build = || f.run(&["build", ctx.to_str().unwrap()]);
    let runs = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };

    let first = build();
    assert_eq!(code(&first), 0, "{}", text(&first.stderr));
    assert_eq!(runs(), 1);
    let id = text(&first.stdout).trim().to_string();

    // The file exists, but --always runs the script again; unchanged output reuses the image.
    let again = build();
    assert_eq!(code(&again), 0, "{}", text(&again.stderr));
    assert_eq!(runs(), 2);
    assert!(
        text(&again.stderr).contains("Refreshing INSTALL files with ./fetch.sh"),
        "{}",
        text(&again.stderr)
    );
    assert_eq!(text(&again.stdout).trim(), id);

    // A new pin changes the file, so the image is rebuilt rather than served stale.
    std::fs::write(ctx.join("pin"), "v2").unwrap();
    let bumped = build();
    assert_eq!(code(&bumped), 0, "{}", text(&bumped.stderr));
    assert_eq!(runs(), 3);
    assert_ne!(text(&bumped.stdout).trim(), id);
}

#[test]
fn mcp_builds_refuse_host_scripts() {
    use std::io::Write;
    use std::process::Stdio;

    let _guard = serial();
    let f = Fake::new("mcp-scripts", true);
    let ctx = f.root.join("ctx");
    std::fs::create_dir_all(&ctx).unwrap();
    let marker = ctx.join("ran");
    write_exec(
        &ctx.join("setup.sh"),
        "#!/bin/sh\ntouch ran\nprintf apk > a.apk\n",
    );

    for directive in ["PROVISION ./setup.sh", "FETCH ./setup.sh\nINSTALL ./a.apk"] {
        std::fs::write(
            ctx.join("Dorkerfile"),
            format!("FROM android:35\n{directive}\n"),
        )
        .unwrap();
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "dorker_build",
                "arguments": {"context": ctx.to_str().unwrap()}
            }
        });
        let mut child = f
            .cmd(&["mcp"])
            .env("DORKER_MCP", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(code(&out), 0, "{}", text(&out.stderr));
        let response: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(!marker.exists(), "MCP must not run {directive}");
        assert!(image_ids(&f).is_empty());
        assert!(f.live_emulators().is_empty());
    }
}

// ---------- dorker test --image: sharded runs on disposable workers ----------

/// Stands in for `am instrument` and splits `$FAKE_TESTS` ("Class#method" words) the way
/// AndroidJUnitRunner does with numShards/shardIndex. Knobs pick a misbehaving shard.
const INSTRUMENT: &str = r#"#!/bin/sh
serial=$1
echo "$serial $2" >> "$FAKE_PIDDIR/instrument.log"
set -- $2
n=1; i=0; filter=; runner=
while [ $# -gt 0 ]; do
  case "$1" in
    -e) case "$2" in numShards) n=$3 ;; shardIndex) i=$3 ;; class) filter=$3 ;; esac; shift 3 ;;
    *) runner=$1; shift ;;
  esac
done
case "$runner" in *nope*)
  echo "INSTRUMENTATION_STATUS: Error=Unable to find instrumentation info for: ComponentInfo{$runner}"
  echo "INSTRUMENTATION_STATUS_CODE: -1"
  echo "android.util.AndroidException: INSTRUMENTATION_FAILED: $runner"
  exit 1 ;;
esac
[ "$FAKE_HANG_SHARD" = "$i" ] && sleep 30 </dev/null >/dev/null 2>&1
k=0
for t in $FAKE_TESTS; do
  class=${t%%#*}; name=${t#*#}
  if [ -n "$filter" ]; then
    case ",$filter," in *",$t,"*|*",$class,"*) ;; *) continue ;; esac
  fi
  if [ -n "$FAKE_IGNORE_SHARDS" ] || [ $((k % n)) -eq "$i" ]; then
    echo "INSTRUMENTATION_STATUS: class=$class"
    echo "INSTRUMENTATION_STATUS: test=$name"
    echo "INSTRUMENTATION_STATUS_CODE: 1"
    echo "INSTRUMENTATION_STATUS: class=$class"
    echo "INSTRUMENTATION_STATUS: test=$name"
    case " $FAKE_FAIL " in
      *" $t "*) echo "INSTRUMENTATION_STATUS: stack=java.lang.AssertionError: boom in $name"; echo "INSTRUMENTATION_STATUS_CODE: -2" ;;
      *) echo "INSTRUMENTATION_STATUS_CODE: 0" ;;
    esac
  fi
  k=$((k + 1))
done
if [ "$FAKE_CRASH_SHARD" = "$i" ]; then
  echo "INSTRUMENTATION_RESULT: shortMsg=Process crashed."
  echo "INSTRUMENTATION_CODE: 0"
  exit 0
fi
[ "$FAKE_NOFINAL_SHARD" = "$i" ] && exit 0
echo "INSTRUMENTATION_RESULT: stream="
echo "INSTRUMENTATION_CODE: -1"
"#;

const RUNNER: &str = "com.x.test/androidx.test.runner.AndroidJUnitRunner";
const SUITE: &str = "a.A#one a.A#two a.B#three a.B#four a.C#five";

/// A fake SDK with a built `suite:1` image (1 GB guests, so small hosts admit a few) and the
/// instrumentation stub installed.
fn suite_fake(name: &str) -> Fake {
    let f = Fake::new(name, true);
    build_image(&f, name, "MEMORY 1GB\n", Some("suite:1"));
    write_exec(&f.root.join("instrument.sh"), INSTRUMENT);
    f
}

impl Fake {
    fn image_test(&self, workers: &str, extra: &[&str]) -> Command {
        let out = self.root.join("results");
        let mut args = vec![
            "test",
            "--image",
            "suite:1",
            "--workers",
            workers,
            "--json",
            "--out",
            out.to_str().unwrap(),
        ];
        if !extra.contains(&"--runner") {
            args.extend(["--runner", RUNNER]);
        }
        args.extend_from_slice(extra);
        self.suite_cmd(&args)
    }

    /// `dorker <args>` with the instrumentation stub and the five-test suite.
    fn suite_cmd(&self, args: &[&str]) -> Command {
        let mut c = self.cmd(args);
        c.env("FAKE_INSTRUMENT", self.root.join("instrument.sh"))
            .env("FAKE_TESTS", SUITE)
            .env("DORKER_HOST_RESERVE_MB", "0")
            .env_remove("FAKE_FAIL")
            .env_remove("FAKE_HANG_SHARD")
            .env_remove("FAKE_CRASH_SHARD")
            .env_remove("FAKE_NOFINAL_SHARD")
            .env_remove("FAKE_IGNORE_SHARDS");
        c
    }

    /// `am instrument` invocations since the last call, as (serial, command).
    fn take_instrument_log(&self) -> Vec<(String, String)> {
        let path = self.piddir.join("instrument.log");
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        log.lines()
            .map(|l| {
                let (s, c) = l.split_once(' ').unwrap();
                (s.to_string(), c.to_string())
            })
            .collect()
    }

    /// Nothing a run started may outlive it: no workers, no emulators, no run manifests.
    fn assert_nothing_left(&self) {
        wait_until("worker emulators to exit", || {
            self.live_emulators().is_empty()
        });
        assert!(ps_json(self).is_empty(), "{:?}", ps_json(self));
        let runs = self.home.join("runs");
        let left = std::fs::read_dir(&runs).map_or(0, |d| d.count());
        assert_eq!(left, 0, "run manifests left in {}", runs.display());
    }
}

trait SpawnOutput {
    fn spawn_output(&mut self) -> std::process::Child;
}

impl SpawnOutput for Command {
    fn spawn_output(&mut self) -> std::process::Child {
        self.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }
}

fn summary(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("{e}: stdout={} stderr={}", text(&o.stdout), text(&o.stderr)))
}

/// Check that the saved reports agree with the summary and with each other; returns the
/// test ids in junit.xml (problems reported as `dorker` cases are left out).
fn check_reports(s: &serde_json::Value) -> Vec<String> {
    let dir = PathBuf::from(s["results_dir"].as_str().unwrap());
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
    assert_eq!(&saved, s, "summary.json matches the printed summary");

    let n = |v: &serde_json::Value| v.as_u64().unwrap();
    let workers = s["workers"].as_array().unwrap();
    let mut dirs = std::collections::HashSet::new();
    for w in workers {
        let wdir = PathBuf::from(w["dir"].as_str().unwrap());
        assert!(dirs.insert(wdir.clone()), "shards share {}", wdir.display());
        let r: serde_json::Value =
            serde_json::from_slice(&std::fs::read(wdir.join("result.json")).unwrap()).unwrap();
        assert_eq!(r["schema"], "dorker.test-shard/1");
        assert_eq!(r["shard"], w["shard"]);
        assert_eq!(r["shard_count"], s["shards"]["requested"]);
        assert_eq!(r["image_id"], s["image"]["id"]);
        assert_eq!(r["status"], w["status"]);
        let ran = n(&w["passed"]) + n(&w["failed"]) + n(&w["errors"]) + n(&w["ignored"]);
        assert_eq!(r["tests"].as_array().unwrap().len() as u64, ran, "{r}");
        for (name, path) in w["artifacts"].as_object().unwrap() {
            assert!(
                Path::new(path.as_str().unwrap()).is_file(),
                "{name} listed but missing"
            );
        }
    }

    let xml = std::fs::read_to_string(dir.join("junit.xml")).unwrap();
    let doc = roxmltree::Document::parse(&xml).expect("junit.xml is valid XML");
    let root = doc.root_element();
    let attr = |k: &str| root.attribute(k).unwrap().parse::<u64>().unwrap();
    for k in ["tests", "failures", "errors", "skipped"] {
        assert_eq!(attr(k), n(&s["junit"][k]), "junit {k}");
    }
    let problems = workers
        .iter()
        .filter(|w| !matches!(w["status"].as_str(), Some("passed" | "failed")))
        .count() as u64
        + s["duplicates"].as_array().unwrap().len() as u64
        + s["cleanup"]["survivors"].as_array().map_or(0, |v| v.len()) as u64;
    let results = n(&s["passed"]) + n(&s["failed"]) + n(&s["errors"]) + n(&s["ignored"]);
    assert_eq!(attr("tests"), results + problems, "{xml}");
    assert_eq!(attr("failures"), n(&s["failed"]));
    assert_eq!(attr("errors"), n(&s["errors"]) + problems);
    assert_eq!(attr("skipped"), n(&s["ignored"]));
    doc.descendants()
        .filter(|e| e.has_tag_name("testcase") && e.attribute("classname") != Some("dorker"))
        .map(|e| {
            format!(
                "{}#{}",
                e.attribute("classname").unwrap(),
                e.attribute("name").unwrap()
            )
        })
        .collect()
}

#[test]
fn image_mode_shards_the_suite_across_disposable_workers() {
    let _guard = serial();
    let f = suite_fake("shards");
    let out = f.image_test("2", &[]).output().unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let s = summary(&out);
    assert_eq!(s["schema"], "dorker.test-run/1");
    assert_eq!(s["verdict"], "passed");
    assert_eq!(s["ok"], true);
    assert_eq!(s["passed"], 5);
    assert_eq!(s["shards"]["requested"], 2);
    assert_eq!(s["shards"]["completed"], 2);
    assert_eq!(s["cleanup"]["status"], "ok", "{s}");

    // One sharded invocation per worker: distinct indices, the same count, each on its own
    // worker's serial; never an unsharded run of the whole suite.
    let calls = f.take_instrument_log();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let workers = s["workers"].as_array().unwrap();
    for (i, w) in workers.iter().enumerate() {
        assert_eq!(w["shard"], i);
        assert_eq!(w["status"], "passed");
        let serial = w["serial"].as_str().unwrap();
        let call = calls
            .iter()
            .find(|(s, _)| s == serial)
            .unwrap_or_else(|| panic!("no instrumentation on {serial}: {calls:?}"));
        assert!(
            call.1
                .contains(&format!("-e numShards 2 -e shardIndex {i} ")),
            "{call:?}"
        );
        assert!(call.1.ends_with(RUNNER), "{call:?}");
        let dir = PathBuf::from(w["dir"].as_str().unwrap());
        assert!(dir.join("instrument.txt").is_file());
        assert!(dir.join("logcat.txt").is_file());
    }
    assert_ne!(workers[0]["serial"], workers[1]["serial"]);
    assert_eq!(
        workers[0]["passed"].as_u64().unwrap() + workers[1]["passed"].as_u64().unwrap(),
        5
    );

    // The reports agree, survive the workers, and together hold every test exactly once.
    let dir = PathBuf::from(s["results_dir"].as_str().unwrap());
    assert!(dir.starts_with(f.root.join("results")), "{}", dir.display());
    f.assert_nothing_left();
    let mut ids = check_reports(&s);
    ids.sort();
    let mut want: Vec<String> = SUITE.split(' ').map(String::from).collect();
    want.sort();
    assert_eq!(ids, want);
    assert_eq!(s["junit"]["tests"], 5);
    for w in workers {
        let wdir = PathBuf::from(w["dir"].as_str().unwrap());
        assert!(wdir.join("emulator.log").is_file());
        assert!(
            !wdir.join("failure.png").exists(),
            "no screenshot for a pass"
        );
        assert!(w["collection_errors"].as_array().unwrap().is_empty(), "{w}");
    }
    let r: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("shards/0/result.json")).unwrap()).unwrap();
    assert_eq!(r["tests"][0]["class"], "a.A");
    assert_eq!(r["tests"][0]["status"], "passed");
    assert!(r["tests"][0]["secs"].is_number(), "{r}");

    // Without --out the results go to the store, and the folder is printed.
    let out = f
        .suite_cmd(&["test", "--image", "suite:1", "--runner", RUNNER])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!("results in {}", f.home.join("results").display())),
        "{err}"
    );
    assert!(
        text(&out.stdout).contains("PASSED (results: "),
        "{}",
        text(&out.stdout)
    );
    f.take_instrument_log();
    f.assert_nothing_left();

    // Runs started in the same second never share a results folder.
    let both: Vec<_> = (0..2)
        .map(|_| f.image_test("1", &[]).spawn_output())
        .collect();
    let dirs: Vec<String> = both
        .into_iter()
        .map(|c| {
            let out = c.wait_with_output().unwrap();
            assert_eq!(code(&out), 0, "{}", text(&out.stderr));
            let s = summary(&out);
            check_reports(&s);
            s["results_dir"].as_str().unwrap().to_string()
        })
        .collect();
    assert_ne!(dirs[0], dirs[1]);
    f.take_instrument_log();
    f.assert_nothing_left();

    // A class filter is passed unchanged to every shard.
    let out = f.image_test("2", &["--class", "a.A"]).output().unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(summary(&out)["passed"], 2);
    let calls = f.take_instrument_log();
    assert_eq!(calls.len(), 2);
    assert!(
        calls.iter().all(|(_, c)| c.contains(" -e class a.A ")),
        "{calls:?}"
    );
    f.assert_nothing_left();

    // A single worker still runs as shard 0 of 1 and gets the whole suite.
    let out = f.image_test("1", &[]).output().unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(summary(&out)["passed"], 5);
    f.assert_nothing_left();
}

#[test]
fn image_mode_never_reports_a_broken_run_as_a_pass() {
    let _guard = serial();
    let f = suite_fake("verdicts");
    let check = |env: &[(&str, &str)], extra: &[&str], verdict: &str, shard_status: &str| {
        let mut c = f.image_test("2", extra);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        let s = summary(&out);
        assert_eq!(code(&out), 7, "{env:?}: {}", text(&out.stderr));
        assert_eq!(s["verdict"], verdict, "{env:?}: {s}");
        assert_eq!(s["ok"], false);
        if !shard_status.is_empty() {
            let statuses: Vec<_> = s["workers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["status"].as_str().unwrap().to_string())
                .collect();
            assert!(
                statuses.iter().any(|st| st == shard_status),
                "{env:?}: {statuses:?}"
            );
        }
        f.take_instrument_log();
        f.assert_nothing_left();
        check_reports(&s);
        s
    };

    let s = check(&[("FAKE_FAIL", "a.B#three")], &[], "failed", "failed");
    assert_eq!(s["failed"], 1);
    assert_eq!(s["passed"], 4);
    assert_eq!(s["failures"][0]["test"], "three");
    assert_eq!(s["failures"][0]["shard"], 0);
    assert!(
        s["failures"][0]["stack"]
            .as_str()
            .unwrap()
            .contains("AssertionError")
    );
    // The failing shard keeps a screenshot of how it ended; the passing one does not.
    let w = &s["workers"];
    let png = PathBuf::from(w[0]["dir"].as_str().unwrap()).join("failure.png");
    assert!(std::fs::read(&png).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(w[0]["artifacts"]["failure.png"], png.to_str().unwrap());
    assert!(w[1]["artifacts"].get("failure.png").is_none());
    let xml = std::fs::read_to_string(
        PathBuf::from(s["results_dir"].as_str().unwrap()).join("junit.xml"),
    )
    .unwrap();
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let failure = doc
        .descendants()
        .find(|e| e.has_tag_name("failure"))
        .unwrap();
    assert_eq!(failure.parent().unwrap().attribute("name"), Some("three"));
    assert_eq!(
        failure.attribute("message"),
        Some("java.lang.AssertionError: boom in three")
    );

    check(
        &[("FAKE_CRASH_SHARD", "1")],
        &[],
        "incomplete",
        "runner_error",
    );
    check(
        &[("FAKE_NOFINAL_SHARD", "0")],
        &[],
        "incomplete",
        "incomplete",
    );
    let s = check(
        &[("FAKE_HANG_SHARD", "1")],
        &["--timeout", "2"],
        "incomplete",
        "timed_out",
    );
    let xml = std::fs::read_to_string(
        PathBuf::from(s["results_dir"].as_str().unwrap()).join("junit.xml"),
    )
    .unwrap();
    assert!(
        xml.contains("name=\"shard 1 timed_out\"") && xml.contains("did not finish within 2s"),
        "{xml}"
    );
    let s = check(
        &[],
        &["--runner", "com.nope/X"],
        "incomplete",
        "not_started",
    );
    assert!(
        s["workers"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Unable to find instrumentation info"),
        "{s}"
    );
    // A runner that ignores the shard arguments runs every test on every worker.
    let s = check(&[("FAKE_IGNORE_SHARDS", "1")], &[], "duplicate_tests", "");
    assert_eq!(s["duplicates"].as_array().unwrap().len(), 5, "{s}");
    // Zero tests across every shard is not a pass.
    check(&[("FAKE_TESTS", "")], &[], "empty", "");
    // A diagnostic that cannot be collected is recorded and changes nothing else.
    let out = f
        .image_test("2", &[])
        .env("FAKE_LOGCAT_HANG", "1")
        .env("DORKER_COLLECT_TIMEOUT_SECS", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let s = summary(&out);
    check_reports(&s);
    let errs = s["workers"][0]["collection_errors"].as_array().unwrap();
    assert!(
        errs.iter().any(|e| e
            .as_str()
            .unwrap()
            .contains("logcat.txt: adb logcat did not finish within 1s")),
        "{s}"
    );
    assert!(text(&out.stderr).contains("could not collect logcat.txt"));
    f.take_instrument_log();
    f.assert_nothing_left();

    // Empty shards are fine when another shard ran tests.
    let out = f
        .image_test("3", &[])
        .env("FAKE_TESTS", "a.A#one")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(summary(&out)["passed"], 1);
    f.assert_nothing_left();
}

#[test]
fn image_mode_startup_failures_and_bad_arguments() {
    let _guard = serial();
    let f = suite_fake("image-errors");

    let out = f
        .image_test("2", &[])
        .env("FAKE_EMU_CRASH", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 5, "{}", text(&out.stderr));
    let s = summary(&out);
    assert_eq!(s["verdict"], "startup_failed");
    // Both workers crash, but in no fixed order: the first failure cancels the pool, so
    // a worker that had not finished starting yet is `not_run`. At least one is
    // `startup_failed`, and none ran tests.
    let workers = s["workers"].as_array().unwrap();
    assert!(
        workers
            .iter()
            .all(|w| w["status"] == "startup_failed" || w["status"] == "not_run"),
        "{s}"
    );
    let failed = workers
        .iter()
        .find(|w| w["status"] == "startup_failed")
        .unwrap_or_else(|| panic!("no worker is startup_failed: {s}"));
    let log = PathBuf::from(failed["dir"].as_str().unwrap()).join("emulator.log");
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("fake emulator crashed: boom"),
        "{}",
        log.display()
    );
    assert!(
        f.take_instrument_log().is_empty(),
        "no tests on a failed pool"
    );
    f.assert_nothing_left();
    check_reports(&s);

    // Not enough room is refused before anything starts.
    let out = f
        .image_test("2", &[])
        .env("DORKER_HOST_RESERVE_MB", "100000000")
        .output()
        .unwrap();
    assert_eq!(code(&out), 8, "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("DORKER_HOST_RESERVE_MB"),
        "{}",
        text(&out.stderr)
    );
    assert!(f.live_emulators().is_empty());
    f.assert_nothing_left();

    for (args, needle) in [
        (
            vec![
                "test",
                "--image",
                "suite:1",
                "--workers",
                "0",
                "--runner",
                RUNNER,
            ],
            "0",
        ),
        (
            vec!["test", "--workers", "2", "--runner", RUNNER],
            "--image",
        ),
        (
            vec!["test", "one", "--image", "suite:1", "--runner", RUNNER],
            "--image",
        ),
        (vec!["test", "--runner", RUNNER], "<INSTANCE>"),
        (
            vec!["test", "--image", "android:35", "--runner", RUNNER],
            "built image",
        ),
        (
            vec!["test", "--image", "nope:1", "--runner", RUNNER],
            "nope:1",
        ),
        (
            vec![
                "test",
                "--image",
                "suite:1",
                "--runner",
                "androidx.test.orchestrator/.AndroidTestOrchestrator",
            ],
            "Orchestrator",
        ),
    ] {
        let out = f.run(&args);
        assert_eq!(code(&out), 2, "{args:?}: {}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains(needle),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    f.assert_nothing_left();
}

#[test]
fn image_mode_interrupts_remove_every_worker() {
    let _guard = serial();
    let f = suite_fake("interrupt");
    for signal in ["-INT", "-TERM"] {
        let child = f
            .image_test("2", &[])
            .env("FAKE_HANG_SHARD", "0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let log = f.piddir.join("instrument.log");
        wait_until("both shards to start", || {
            std::fs::read_to_string(&log).is_ok_and(|l| l.lines().count() == 2)
        });
        let _ = Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status();
        let out = child.wait_with_output().unwrap();
        assert_eq!(code(&out), 130, "{signal}: {}", text(&out.stderr));
        let s = summary(&out);
        assert_eq!(s["verdict"], "cancelled");
        f.take_instrument_log();
        f.assert_nothing_left();
        check_reports(&s);
    }
}

#[test]
fn instance_mode_test_output_is_unchanged() {
    let _guard = serial();
    let f = suite_fake("instance-mode");
    assert_eq!(code(&f.run(&["run", "-d", "--name", "one", "suite:1"])), 0);
    let out = f
        .cmd(&["test", "one", "--runner", RUNNER, "--json"])
        .env("FAKE_INSTRUMENT", f.root.join("instrument.sh"))
        .env("FAKE_TESTS", SUITE)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "crashed",
            "errors",
            "failed",
            "failed_to_start",
            "failures",
            "ignored",
            "log_dir",
            "ok",
            "passed",
            "timed_out"
        ]
    );
    assert_eq!(v["passed"], 5);
    let calls = f.take_instrument_log();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].1.contains("numShards"), "{calls:?}");
    // The instance is the caller's: it keeps running.
    assert_eq!(ps_json(&f)[0]["status"], "READY");
    assert_eq!(code(&f.run(&["rm", "-f", "one"])), 0);
}
