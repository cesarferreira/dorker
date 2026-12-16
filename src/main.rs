mod bench;
mod build;
mod commands;
mod commit;
mod config;
mod doctor;
mod dorkerfile;
mod errors;
mod images;
mod interactive;
mod junit;
mod log;
mod ls;
mod mcp;
mod pool;
mod prune;
mod registry;
mod runtime;
mod sdk;
mod skill;
mod store;
mod style;
mod templates;
mod testcmd;
mod testrun;
#[cfg(test)]
mod testutil;
mod units;
mod versions;
mod xapk;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "dorker",
    version,
    about = "Docker for headless Android emulator environments"
)]
struct Cli {
    /// Print what dorker decides and runs (emulator command line, boot mode, timings) to stderr.
    /// Also enabled by DORKER_VERBOSE=1
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Check system requirements
    Doctor {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Pick Android and Android Auto versions and launch a background emulator
    #[command(visible_alias = "i")]
    Interactive {
        /// Name this emulator instead of generating a name from the versions
        #[arg(long)]
        name: Option<String>,
        /// Rebuild the image and launch a new instance even if one is already running
        #[arg(long)]
        rebuild: bool,
    },
    /// Build an image from a Dorkerfile
    Build {
        /// Build context directory
        #[arg(default_value = ".")]
        context: std::path::PathBuf,
        /// Dorkerfile path (default: <context>/Dorkerfile)
        #[arg(short, long)]
        file: Option<std::path::PathBuf>,
        /// Name and optionally tag the image, e.g. myapp:latest
        #[arg(short, long)]
        tag: Option<String>,
        /// Rebuild even if an identical image is cached
        #[arg(long)]
        no_cache: bool,
        /// Seconds to wait for Android to boot
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Install a missing system image without asking (also DORKER_PULL=1). Google's
        /// `android` CLI accepts the SDK licences for you when it installs.
        #[arg(long)]
        pull: bool,
    },
    /// List images
    Images {
        #[arg(long)]
        json: bool,
    },
    /// Remove an image tag; the image's last tag, or its id, removes the image
    Rmi { image: String },
    /// Show images, instances and the disk space they use
    #[command(alias = "df")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Free disk: remove unused images (and optionally stopped instances)
    Prune {
        /// Also remove tagged images that no instance uses (default: untagged ones only)
        #[arg(short, long)]
        all: bool,
        /// Also remove instances that are not running (stopped, failed, crashed)
        #[arg(long)]
        instances: bool,
        /// Only things last used (images) or created (instances) longer ago, e.g. 7d, 12h
        #[arg(long)]
        older_than: Option<String>,
        /// Show what would be removed and exit
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// List the Android versions you can use (installed, and available to pull)
    Versions {
        /// Only this API level, e.g. 37
        api: Option<u32>,
        /// Include Wear, TV, tablet and other non-phone flavours
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Install a system image (`dorker pull android:35`), or download a shared image from a
    /// registry (`dorker pull ghcr.io/your-org/gearhead:18.0`)
    Pull {
        /// `android:<api>` or `registry/repository[:tag]`; omit to install the `FROM` image of
        /// ./Dorkerfile
        image: Option<String>,
        /// Dorkerfile to read when no image is given (default: ./Dorkerfile)
        #[arg(short, long)]
        file: Option<std::path::PathBuf>,
    },
    /// Upload an image to a registry, e.g. `dorker push myapp:ready ghcr.io/your-org/myapp:ready`.
    /// Each CPU architecture is stored next to the others under the same tag.
    Push {
        /// Local image (tag or id)
        image: String,
        /// Where to push it: `registry/repository[:tag]` (default: the image's own name, when
        /// that is a registry reference)
        reference: Option<String>,
        /// Folder for the compressed parts while they upload (several GB; removed afterwards).
        /// Default: DORKER_TMP, else `tmp` in the config file, else <home>/tmp. Use a fast
        /// local disk when the store is on a network mount
        #[arg(long, value_name = "DIR")]
        tmp_dir: Option<std::path::PathBuf>,
        /// Print the result as JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Create a Dorkerfile (and helper files) from a template, here or in a folder
    Init {
        /// Template to use (default: basic); `dorker templates` lists them
        #[arg(short, long)]
        template: Option<String>,
        /// Folder to create the files in (default: the current directory)
        dir: Option<std::path::PathBuf>,
        /// Overwrite files that already exist
        #[arg(long)]
        force: bool,
        /// List the templates and exit
        #[arg(long)]
        list: bool,
    },
    /// Show the settings in effect and where they come from, or manage the config file
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
        #[arg(long)]
        json: bool,
    },
    /// List the project templates, or show what one contains
    Templates {
        /// Show this template's files and notes
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage the dorker skill for AI coding agents
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Run a Model Context Protocol server on stdio, so AI agents can drive dorker
    Mcp,
    /// Run instrumentation tests in an instance, or in parallel shards on disposable
    /// instances of an image (--image)
    Test {
        /// Instance to run the tests in (or use --image)
        #[arg(required_unless_present = "image", conflicts_with = "image")]
        instance: Option<String>,
        /// Start disposable instances of this built image (with the app and test APK
        /// installed), split the suite across them with AndroidJUnitRunner's
        /// numShards/shardIndex, and remove them afterwards
        #[arg(long)]
        image: Option<String>,
        /// Number of instances (and shards) in --image mode
        #[arg(long, requires = "image", value_parser = clap::value_parser!(u32).range(1..))]
        workers: Option<u32>,
        /// Seconds each --image instance may take to boot
        #[arg(long, requires = "image")]
        startup_timeout: Option<u64>,
        /// Instrumentation runner, e.g. com.example.test/androidx.test.runner.AndroidJUnitRunner
        #[arg(long)]
        runner: String,
        /// Limit to a class or class#method (comma separated); the same filter in every shard
        #[arg(long)]
        class: Option<String>,

        /// Seconds before the run (with --image: each shard) is aborted
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Print the result as JSON on stdout
        #[arg(long)]
        json: bool,
        /// Also copy the logs (instrument.txt, logcat.txt) to this folder. They are otherwise
        /// kept inside the instance, which `dorker rm` deletes. With --image, results go to
        /// <out>/<run-id> (default: ~/.dorker/results/<run-id>)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// With --image: start the workers even when the capacity check says they do not fit
        /// (the failure is printed as a warning)
        #[arg(long, requires = "image")]
        force: bool,
    },
    /// Measure boot, restore, install and resource numbers for an image
    Bench {
        /// android:<api> or a built image
        image: String,
        #[arg(long, default_value_t = 3)]
        runs: u32,
        /// APK to time the install of
        #[arg(long)]
        apk: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// GPU mode for base `android:<api>` images
        #[arg(long)]
        gpu: Option<String>,
        /// Skip the (slow) idle CPU and memory measurement
        #[arg(long)]
        skip_idle: bool,
        /// Package to launch and time (default: the image's `CMD launch` package)
        #[arg(long)]
        launch: Option<String>,
        /// Also time the plain official emulator (cold, and with its own quickboot
        /// snapshot) as a baseline. Base `android:<api>` images only.
        #[arg(long)]
        baseline: bool,
        /// Install a missing system image without asking (also DORKER_PULL=1). Google's
        /// `android` CLI accepts the SDK licences for you when it installs.
        #[arg(long)]
        pull: bool,
    },
    /// Launch an instance from an image (e.g. android:35)
    Run {
        /// Image to run (e.g. android:35 or myapp:latest). Omit it to build and run the
        /// Dorkerfile in this folder.
        image: Option<String>,
        /// Dorkerfile to run when no image is given (default: ./Dorkerfile)
        #[arg(short, long)]
        file: Option<std::path::PathBuf>,
        /// Instance name (default: generated)
        #[arg(long)]
        name: Option<String>,
        /// Return once Android is ready instead of staying attached
        #[arg(short, long)]
        detach: bool,
        /// Remove the instance when it stops
        #[arg(long)]
        rm: bool,
        /// Guest RAM, e.g. 2GB (overriding an image's value disables its snapshot)
        #[arg(long)]
        memory: Option<String>,
        /// Virtual CPU count (overriding an image's value disables its snapshot)
        #[arg(long)]
        cpus: Option<u32>,
        /// Emulator console port (even, 5554..=5680); ADB uses port+1
        #[arg(long)]
        adb_port: Option<u16>,
        /// Seconds to wait for Android to boot
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Emulator GPU mode for base images: swiftshader_indirect (default), host,
        /// angle_indirect, guest, off, auto. Built images fix this in their Dorkerfile.
        #[arg(long)]
        gpu: Option<String>,
        /// Print the started instance as JSON on stdout (requires --detach)
        #[arg(long)]
        json: bool,
        /// Install a missing system image without asking (also DORKER_PULL=1). Google's
        /// `android` CLI accepts the SDK licences for you when it installs.
        #[arg(long)]
        pull: bool,
        /// Stream the device's log (logcat) while attached
        #[arg(long)]
        logs: bool,
    },
    /// List instances
    Ps {
        /// Show stopped instances too
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run adb against a ready instance by name or ID, e.g. dorker adb t1 shell
    Adb {
        instance: String,
        /// adb command and arguments (the serial is supplied by dorker)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Run an Android shell command in an instance
    Exec {
        /// Print {exit_code, stdout, stderr} as JSON (put before the instance)
        #[arg(long)]
        json: bool,
        instance: String,
        /// Command to run, e.g. "pm list packages"
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Install an APK into an instance
    Install {
        instance: String,
        apk: std::path::PathBuf,
        /// Print the result as JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Capture a PNG screenshot (use `-` as the output to write the PNG to stdout)
    Screenshot {
        instance: String,
        output: std::path::PathBuf,
        /// Print {path, bytes} as JSON on stdout
        #[arg(long)]
        json: bool,
        /// Seconds to wait for a non-blank frame (e.g. just after a cold boot); 0 disables
        #[arg(long, default_value_t = 10)]
        wait: u64,
    },
    /// Show Android logcat for an instance
    Logs {
        instance: String,
        /// Stream until interrupted
        #[arg(short, long)]
        follow: bool,
        /// Print only the last N lines and exit
        #[arg(long)]
        tail: Option<u32>,
    },
    /// Restart a stopped instance (cold boot; keeps its data)
    Start {
        instance: String,
        /// Seconds to wait for Android to boot
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Print the instance as JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Save a running instance as a new image (keeps what you set up on the device)
    Commit {
        /// Instance name or id (must be READY; it is stopped by the commit)
        instance: String,
        /// Name for the new image, e.g. `myapp:signed-in`
        #[arg(short, long)]
        tag: Option<String>,
        /// Print the result as JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Stop a running instance
    Stop {
        /// Instances to stop; none stops every running instance (like --all)
        instances: Vec<String>,
        /// Stop every running instance (the default when no instance is named)
        #[arg(long, conflicts_with = "instances")]
        all: bool,
        /// Also stop emulators dorker started that have no instance record (they may belong
        /// to another DORKER_HOME); asks first unless --yes
        #[arg(long, conflicts_with = "instances")]
        orphans: bool,
        /// Do not ask before stopping orphaned emulators
        #[arg(short, long)]
        yes: bool,
    },
    /// Remove an instance and its data
    Rm {
        #[arg(required = true)]
        instances: Vec<String>,
        /// Stop the instance first if it is running
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SkillAction {
    /// Install the dorker skill for AI agents into ~/.agents/skills/dorker
    Install,
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Print where the config file is
    Path,
    /// Write an example config file (every setting commented out)
    Init {
        /// Replace the file if it exists
        #[arg(long)]
        force: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    let env_on = std::env::var_os("DORKER_VERBOSE").is_some_and(|v| !v.is_empty() && v != "0");
    log::set_verbose(cli.verbose || env_on);
    log::vlog!(
        "dorker {} on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // Parse errors already carry `file:line:col` and an `error:` line.
            let is_parse = e
                .downcast_ref::<errors::Coded>()
                .is_some_and(|c| c.inner.downcast_ref::<dorkerfile::ParseError>().is_some());
            if is_parse {
                eprintln!("{e:#}");
            } else {
                eprintln!("error: {e:#}");
            }
            std::process::exit(errors::code_of(&e));
        }
    }
}

fn run(cli: Cli) -> Result<i32> {
    // An invalid config file is reported once, up front, naming the file. `config` and
    // `templates` still work, so the file can be inspected and fixed.
    if !matches!(
        cli.command,
        Command::Config { .. } | Command::Templates { .. }
    ) {
        config::get().map_err(errors::with(errors::CONFIG))?;
    }
    match cli.command {
        Command::Doctor { json } => doctor::run(json),
        Command::Interactive { rebuild, name } => interactive::run(rebuild, name),
        Command::Run {
            image,
            file,
            name,
            detach,
            rm,
            memory,
            cpus,
            adb_port,
            timeout,
            gpu,
            json,
            pull,
            logs,
        } => {
            let image = commands::run_target(image, file.as_deref(), timeout, pull)?;
            commands::run(commands::RunArgs {
                image,
                name,
                detach,
                rm,
                memory,
                cpus,
                adb_port,
                timeout,
                gpu,
                json,
                pull,
                logs,
                android_auto: None,
                owner: None,
                cancel: None,
                quiet: false,
            })
        }
        Command::Build {
            context,
            file,
            tag,
            no_cache,
            timeout,
            pull,
        } => build::build(build::BuildArgs {
            file,
            tag,
            context,
            timeout,
            no_cache,
            pull,
        }),
        Command::Versions { api, all, json } => versions::run(api, all, json),
        Command::Pull { image, file } => match image
            .as_deref()
            .map(registry::Reference::parse)
            .transpose()
            .map_err(errors::with(errors::CONFIG))?
            .flatten()
        {
            Some(r) if file.is_none() => registry::pull_cmd(&r),
            _ => commands::pull(image.as_deref(), file.as_deref()),
        },
        Command::Push {
            image,
            reference,
            tmp_dir,
            json,
        } => registry::push(&image, reference.as_deref(), tmp_dir.as_deref(), json),
        Command::Init {
            template,
            dir,
            force,
            list,
        } => {
            if list {
                templates::list(false)
            } else {
                templates::init(template.as_deref(), dir.as_deref(), force)
            }
        }
        Command::Config { action, json } => match action {
            None => config::show(json),
            Some(ConfigAction::Path) => config::print_path(),
            Some(ConfigAction::Init { force }) => config::init(force),
        },
        Command::Templates { name, json } => match name {
            Some(n) => templates::show(&n, json),
            None => templates::list(json),
        },
        Command::Mcp => mcp::serve(),
        Command::Skill { action } => match action {
            SkillAction::Install => skill::install(),
        },
        Command::Test {
            instance,
            image,
            workers,
            startup_timeout,
            runner,
            class,
            timeout,
            json,
            out,
            force,
        } => match image {
            Some(image) => testrun::run(testrun::ImageTestArgs {
                image,
                workers: workers.unwrap_or(1),
                runner,
                class,
                timeout,
                startup_timeout: startup_timeout.unwrap_or(300),
                json,
                out,
                force,
            }),
            None => testcmd::run(
                instance.as_deref().unwrap_or_default(),
                &runner,
                class.as_deref(),
                timeout,
                json,
                out.as_deref(),
            ),
        },
        Command::Bench {
            image,
            runs,
            apk,
            json,
            timeout,
            gpu,
            skip_idle,
            launch,
            baseline,
            pull,
        } => bench::run(bench::BenchArgs {
            image,
            runs: runs.max(1),
            apk,
            json,
            timeout,
            gpu,
            skip_idle,
            launch,
            baseline,
            pull,
        }),
        Command::Images { json } => commands::images(json),
        Command::Rmi { image } => commands::rmi(&image),
        Command::Ls { json } => ls::run(json),
        Command::Prune {
            all,
            instances,
            older_than,
            dry_run,
            yes,
            json,
        } => prune::run(prune::PruneArgs {
            all,
            instances,
            older_than,
            dry_run,
            yes,
            json,
        }),
        Command::Ps { all, json } => commands::ps(all, json),
        Command::Adb { instance, args } => commands::adb(&instance, &args),
        Command::Exec {
            json,
            instance,
            command,
        } => commands::exec(&instance, &command, json),
        Command::Install {
            instance,
            apk,
            json,
        } => commands::install(&instance, &apk, json),
        Command::Screenshot {
            instance,
            output,
            json,
            wait,
        } => commands::screenshot(&instance, &output, json, wait),
        Command::Logs {
            instance,
            follow,
            tail,
        } => commands::logs(&instance, follow, tail),
        Command::Start {
            instance,
            timeout,
            json,
        } => commands::start_existing(&instance, timeout, json),
        Command::Commit {
            instance,
            tag,
            json,
        } => commit::run(&instance, tag.as_deref(), json),
        Command::Stop {
            instances,
            all,
            orphans,
            yes,
        } => {
            if all || orphans || instances.is_empty() {
                commands::stop_all(all || instances.is_empty(), orphans, yes)
            } else {
                commands::each(&instances, commands::stop)
            }
        }
        Command::Rm { instances, force } => commands::each(&instances, |i| commands::rm(i, force)),
    }
}
