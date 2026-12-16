//! Interactive Android Auto builds. Keep one bundle per app version across Android APIs.
use crate::style::Style;
use crate::{build, commands, dorkerfile, images, runtime, sdk, store, versions};
use anyhow::{Context, Result, bail, ensure};
use dialoguer::{
    FuzzySelect, console,
    theme::{ColorfulTheme, Theme},
};
use fuzzy_matcher::skim::SkimMatcherV2;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Command;

const PACKAGE: &str = "com.google.android.projection.gearhead";
const BUNDLE: &str = "com.google.android.projection.gearhead.xapk";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Missing,
    Downloaded,
    Ready,
    Running,
}

impl Status {
    fn download(present: bool) -> Self {
        if present {
            Self::Downloaded
        } else {
            Self::Missing
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Missing => "not downloaded",
            Self::Downloaded => "downloaded",
            Self::Ready => "ready to launch",
            Self::Running => "running",
        }
    }

    fn styled(self, style: Style) -> String {
        match self {
            Self::Missing => style.dim("Available"),
            Self::Downloaded => style.yellow("Downloaded"),
            Self::Ready => style.green("Ready to launch"),
            Self::Running => style.cyan("Running"),
        }
    }
}

fn display_name(name: &str) -> String {
    if let Some((api, flavour)) = name
        .strip_prefix("android:")
        .and_then(|s| s.split_once('-'))
    {
        let variant = if flavour.ends_with("_ps16k") {
            "16 KB"
        } else {
            "Standard"
        };
        format!("API {api:<6}  {variant}")
    } else {
        name.to_owned()
    }
}

// Keep ANSI styling out of the search strings and measure the plain ASCII labels.
struct PickerTheme {
    base: ColorfulTheme,
    rows: Vec<(String, Status)>,
    width: usize,
    style: Style,
}

impl Theme for PickerTheme {
    fn format_fuzzy_select_prompt_item(
        &self,
        f: &mut dyn fmt::Write,
        text: &str,
        active: bool,
        highlight: bool,
        matcher: &SkimMatcherV2,
        query: &str,
    ) -> fmt::Result {
        self.base
            .format_fuzzy_select_prompt_item(f, text, active, highlight, matcher, query)?;
        if let Some((_, status)) = self.rows.iter().find(|(name, _)| name == text) {
            let gap = self.width - text.len() + 4;
            write!(f, "{:gap$}{}", "", status.styled(self.style))?;
        }
        Ok(())
    }

    fn format_fuzzy_select_prompt(
        &self,
        f: &mut dyn fmt::Write,
        prompt: &str,
        query: &str,
        pos: usize,
    ) -> fmt::Result {
        self.base.format_fuzzy_select_prompt(f, prompt, query, pos)
    }

    fn format_input_prompt_selection(
        &self,
        f: &mut dyn fmt::Write,
        prompt: &str,
        selected: &str,
    ) -> fmt::Result {
        self.base.format_input_prompt_selection(f, prompt, selected)
    }
}

fn choose(
    title: &str,
    mut choices: Vec<(String, Status)>,
    previous: Option<&str>,
) -> Result<Option<String>> {
    // Keep the default visible even when it was below the first page.
    choices.sort_by_key(|(name, _)| Some(name.as_str()) != previous);
    let style = Style::stderr();
    // A pipe has no cursor or key events. Accept exact version names, never menu positions.
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        eprintln!("{title}");
        for (name, status) in &choices {
            eprintln!("  {name}  [{}]", status.label());
        }
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 || line.trim().is_empty() {
            return Ok(None);
        }
        ensure!(
            choices.iter().any(|(name, _)| name == line.trim()),
            "unknown {title} version: {}",
            line.trim()
        );
        return Ok(Some(line.trim().to_owned()));
    }

    console::set_colors_enabled_stderr(style.on);
    let base = ColorfulTheme {
        fuzzy_match_highlight_style: console::Style::new()
            .for_stderr()
            .yellow()
            .bold()
            .underlined(),
        ..Default::default()
    };
    let rows: Vec<_> = choices
        .iter()
        .map(|(name, status)| (display_name(name), *status))
        .collect();
    let width = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let theme = PickerTheme {
        base,
        rows,
        width,
        style,
    };
    eprintln!(
        "\n{}",
        style.dim("Type to filter · ↑/↓ move · Enter select · Esc cancel")
    );
    let selected = FuzzySelect::with_theme(&theme)
        .with_prompt(style.cyan(title))
        .items(theme.rows.iter().map(|(name, _)| name))
        .default(0)
        .max_length(10)
        .interact_opt()?;
    Ok(selected.map(|index| choices[index].0.clone()))
}

fn android_images(sdk: &sdk::Sdk) -> Result<Vec<(String, Status)>> {
    eprintln!("Reading Google's SDK repository...");
    let remote = sdk
        .list_remote_images("system-images/*")
        .inspect_err(|e| {
            eprintln!("Could not read the repository ({e}); showing installed images only.")
        })
        .ok();
    let rows = versions::build_rows(
        remote.as_deref().unwrap_or_default(),
        &sdk.system_images(),
        sdk::host_abi(),
        false,
        None,
    );
    let mut images = Vec::new();
    for row in rows {
        for flavour in row.flavours {
            if matches!(
                flavour.name.as_str(),
                "google_apis_playstore" | "google_apis_playstore_ps16k"
            ) {
                let api = sdk::version_label(row.api, row.minor);
                let name = flavour.name.trim_start_matches("google_apis_");
                images.push((
                    format!("android:{api}-{name}"),
                    Status::download(flavour.installed),
                ));
            }
        }
    }
    ensure!(
        !images.is_empty(),
        "no Google Play images found; try `dorker pull android:36-playstore`"
    );
    Ok(images)
}

fn apkeep(app: &str) -> Command {
    let mut cmd = Command::new("apkeep");
    cmd.args([
        "-a",
        app,
        "-d",
        "apk-pure",
        "-o",
        "acknowledge_dangers=true",
    ]);
    cmd
}

// The full version is passed back to apkeep and used as a directory name.
fn version_key(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.strip_suffix("-release").unwrap_or(value).split('.');
    let key = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(key)
}

fn recent(list: &str) -> Vec<String> {
    let mut versions = BTreeMap::new();
    for word in list.split(|c: char| c.is_whitespace() || c == ',' || c == '|') {
        if let Some(key) = version_key(word) {
            versions.insert(key, word.to_string());
        }
    }
    versions.into_values().rev().take(5).collect()
}

fn auto_versions(root: &Path) -> Result<Vec<(String, Status)>> {
    eprintln!("Reading Android Auto versions from apkeep...");
    let mut choices = Vec::new();
    match apkeep(PACKAGE).arg("-l").arg(root).output() {
        Ok(out) if out.status.success() => {
            for version in recent(&String::from_utf8_lossy(&out.stdout)) {
                let downloaded = root.join(&version).join(BUNDLE).is_file();
                choices.push((version, Status::download(downloaded)));
            }
        }
        Ok(out) => eprintln!("apkeep: {}", String::from_utf8_lossy(&out.stderr).trim()),
        Err(e) => eprintln!("Could not run apkeep: {e}. Install it with `cargo install apkeep`."),
    }
    if choices.is_empty() {
        eprintln!("No releases returned; showing downloaded builds only.");
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let version = entry.file_name().to_string_lossy().into_owned();
        if version_key(&version).is_some()
            && entry.path().join(BUNDLE).is_file()
            && !choices.iter().any(|(v, _)| v == &version)
        {
            choices.push((version, Status::Downloaded));
        }
    }
    choices.sort_by_key(|(v, _)| std::cmp::Reverse(version_key(v)));
    ensure!(
        !choices.is_empty(),
        "no Android Auto builds available; check apkeep and your connection"
    );
    Ok(choices)
}

fn download(context: &Path, version: &str) -> Result<()> {
    let bundle = context.join(BUNDLE);
    if bundle.is_file() {
        return Ok(());
    }
    // apkeep can include the version in the filename. Publish only a completed download.
    let tmp = context.join(store::new_id());
    fs::create_dir(&tmp)?;
    let result = (|| {
        eprintln!("Downloading Android Auto {version}...");
        let out = apkeep(&format!("{PACKAGE}@{version}")).arg(&tmp).output()?;
        let files = fs::read_dir(&tmp)?.collect::<io::Result<Vec<_>>>()?;
        let bundles: Vec<_> = files
            .iter()
            .map(|f| f.path())
            .filter(|p| crate::xapk::is_bundle(p))
            .collect();
        if !out.status.success() || bundles.len() != 1 {
            bail!(
                "apkeep failed to download an XAPK for {version}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        zip::ZipArchive::new(fs::File::open(&bundles[0])?)
            .context("invalid Android Auto bundle")?;
        fs::rename(&bundles[0], bundle)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(tmp);
    result
}

fn recipe(android: &str) -> String {
    let template = include_str!("../templates/android-auto/Dorkerfile");
    let settings = template
        .lines()
        .filter(|line| {
            !line.starts_with('#') && !line.starts_with("FROM ") && !line.starts_with("FETCH ")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("FROM {android}\n{settings}\n")
}

fn running(
    store: &store::Store,
    image: &str,
    name: Option<&str>,
) -> Result<Option<store::Instance>> {
    Ok(store
        .load_all()?
        .into_iter()
        .filter(|inst| {
            inst.image_id.as_deref() == Some(image)
                && name.is_none_or(|n| inst.name == n)
                && inst.owner.is_none()
                && inst.state == store::State::Ready
                && runtime::is_our_process(inst)
        })
        .max_by_key(|inst| inst.created_at))
}

// Preview the exact build key without pulling a missing SDK image or running any scripts.
fn mark_cached(
    store: &store::Store,
    sdk: &sdk::Sdk,
    source: &str,
    root: &Path,
    choices: &mut [(String, Status)],
    name: Option<&str>,
) -> Result<()> {
    let df = dorkerfile::parse("Dorkerfile", source)?;
    let Ok(sys) = sdk.resolve(&df.from) else {
        return Ok(());
    };
    let images = images::list(store)?;
    if !images.iter().any(|m| m.system_image == sys.package) {
        return Ok(());
    }
    let revision = sdk.system_image_revision(&sys)?;
    let emulator = sdk.emulator_version()?;
    for (version, status) in choices {
        if *status != Status::Downloaded {
            continue;
        }
        let context = root.join(&*version).canonicalize()?;
        let apks = build::resolve_apks(&df, &context)?;
        let fingerprint = build::fingerprint(&build::Inputs {
            df: &df,
            system_image: &sys.package,
            system_image_revision: &revision,
            abi: &sys.abi,
            flavour: &sys.flavour,
            emulator_version: &emulator,
            apks: &apks,
            provisions: &[],
        });
        if let Some(image) = images.iter().find(|m| m.fingerprint == fingerprint) {
            *status = if running(store, &image.id, name)?.is_some() {
                Status::Running
            } else {
                Status::Ready
            };
        }
    }
    Ok(())
}

pub fn run(rebuild: bool, name: Option<String>) -> Result<i32> {
    commands::validate_name(name.as_deref())?;
    let sdk = sdk::Sdk::locate()?;
    let store = store::Store::open()?;
    let root = store.root().join("interactive");
    let last = root.join("last");
    let previous = fs::read_to_string(&last).unwrap_or_default();
    let mut defaults = previous.lines();
    let Some(android) = choose(
        "Android · Google Play",
        android_images(&sdk)?,
        defaults.next(),
    )?
    else {
        return Ok(0);
    };
    fs::create_dir_all(&root)?;
    let source = recipe(&android);
    let mut choices = auto_versions(&root)?;
    mark_cached(&store, &sdk, &source, &root, &mut choices, name.as_deref())?;
    let style = Style::stderr();
    if rebuild {
        eprintln!(
            "{}",
            style.yellow("Rebuild enabled: launch a new emulator even if one is running.")
        );
    }
    eprintln!(
        "Enter launches in the background. Missing downloads use APKPure and may accept Android SDK licences."
    );
    let Some(version) = choose("Android Auto", choices, defaults.next())? else {
        return Ok(0);
    };
    eprintln!(
        "\n{} + Android Auto {}",
        style.cyan(&android),
        style.green_bold(&version)
    );
    let context = root.join(&version);
    let dir = context.join(android.trim_start_matches("android:"));
    fs::create_dir_all(&dir)?;
    download(&context, &version)?;
    let file = dir.join("Dorkerfile");
    fs::write(&file, source)?;
    // Recheck the fingerprint and live process after the picker closes.
    let image = build::build_image(&build::BuildArgs {
        context,
        file: Some(file),
        tag: None,
        no_cache: rebuild,
        timeout: 300,
        pull: true,
    })?;
    let full_version = version.trim_end_matches("-release");
    let inst = match running(&store, &image.id, name.as_deref())? {
        Some(inst) if !rebuild => {
            eprintln!("{}", style.cyan("Already running"));
            inst
        }
        _ => {
            let started = commands::start(
                &commands::RunArgs {
                    image: image.id,
                    name,
                    android_auto: Some(full_version.to_owned()),
                    detach: true,
                    rm: true,
                    memory: None,
                    cpus: None,
                    adb_port: None,
                    timeout: 300,
                    gpu: None,
                    json: false,
                    pull: false,
                    logs: false,
                    owner: None,
                    cancel: None,
                    quiet: false,
                },
                false,
            )?;
            let inst = started.inst;
            if let Err(err) = build::adb_checked(
                &sdk,
                &inst.serial(),
                &[
                    "shell",
                    "settings",
                    "put",
                    "global",
                    "device_name",
                    &inst.name,
                ],
                "setting Android device name",
            ) {
                eprintln!("warning: {err}");
            }
            inst
        }
    };
    if let Err(e) = fs::write(last, format!("{android}\n{version}\n")) {
        eprintln!("Could not save last selection: {e}");
    }
    eprintln!(
        "{} is ready\n  Android        API {}\n  Android Auto   {}\n  ADB            {}\n  Stop           dorker stop {}",
        style.green_bold(&inst.name),
        sdk::version_label(inst.api, inst.api_minor),
        full_version,
        inst.serial(),
        inst.name
    );
    println!("{}", inst.id);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_aligns_statuses_across_variants_and_selection() {
        let rows = vec![
            (
                display_name("android:37.2-playstore_ps16k"),
                Status::Missing,
            ),
            (display_name("android:36-playstore"), Status::Downloaded),
        ];
        let theme = PickerTheme {
            base: ColorfulTheme::default(),
            width: rows[1].0.len(),
            rows,
            style: Style { on: true },
        };
        let render = |index: usize| {
            let mut line = String::new();
            theme
                .format_fuzzy_select_prompt_item(
                    &mut line,
                    &theme.rows[index].0,
                    index == 0,
                    true,
                    &SkimMatcherV2::default(),
                    "3",
                )
                .unwrap();
            crate::style::strip_ansi(&line)
        };
        let a = render(0);
        let b = render(1);
        assert_eq!(
            a.chars().position(|c| c == '1'),
            b.chars().position(|c| c == 'S')
        );
        assert_eq!(
            a.trim_end_matches("Available").chars().count(),
            b.trim_end_matches("Downloaded").chars().count()
        );
    }

    #[test]
    fn newest_five_numeric_versions_preserve_apkeep_suffix() {
        let list = "Versions available for com.google.android.projection.gearhead on APKPure:\n| 9.0.100-release, 18.1.2-release, 18.1.10-release, 18.1.2-release, 17.2.3, 17.2.4, 17.2.5, ../../99.1.2";
        assert_eq!(
            recent(list),
            [
                "18.1.10-release",
                "18.1.2-release",
                "17.2.5",
                "17.2.4",
                "17.2.3"
            ]
        );
    }
}
