//! `clamp deploy`: plan → approve → apply → verify a release on one Linux host
//! over SSH with systemd (see the README). Every outside effect goes through
//! [`Runner`], so tests assert the exact command order without a network.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustclamp::config::Config;

/// Host-key checking stays on: an unknown or changed key fails the command.
const SSH_OPTIONS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes"];

/// Runs one program and returns its standard output, or an error when it
/// cannot start or exits non-zero.
pub trait Runner {
    /// Runs `program` with `args`.
    fn run(&mut self, program: &str, args: &[String]) -> Result<String, String>;
}

/// Runs real processes, echoing each command to standard error first.
struct System;

impl Runner for System {
    fn run(&mut self, program: &str, args: &[String]) -> Result<String, String> {
        eprintln!("$ {}", shell_line(program, args));
        let output = Command::new(program)
            .args(args)
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| format!("cannot start {program}: {error}"))?;
        if !output.status.success() {
            return Err(format!("{program} failed ({})", output.status));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// `--dry-run`: prints each command and runs nothing.
struct DryRun;

impl Runner for DryRun {
    fn run(&mut self, program: &str, args: &[String]) -> Result<String, String> {
        println!("$ {}", shell_line(program, args));
        Ok(String::new())
    }
}

/// The command as a line a shell runs the same way, for copy and paste.
fn shell_line(program: &str, args: &[String]) -> String {
    let quote = |arg: &String| {
        if arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=@:".contains(c))
        {
            arg.clone()
        } else {
            format!("'{}'", arg.replace('\'', r"'\''"))
        }
    };
    std::iter::once(program.to_owned())
        .chain(args.iter().map(quote))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The flags after `clamp deploy`.
#[derive(Default)]
pub struct Options {
    yes: bool,
    dry_run: bool,
}

/// `deploy.toml` in the project root: flat `key = "value"` lines.
#[derive(Debug)]
struct Target {
    host: String,
    path: String,
    binary: String,
    service: String,
    health_url: String,
    queue_service: Option<String>,
    scheduler_service: Option<String>,
    target: Option<String>,
}

/// What `plan` found: shown to the user before anything changes.
#[derive(Debug)]
struct Plan {
    revision: String,
    binary: PathBuf,
    current: Option<String>,
    current_revision: Option<String>,
    missing_keys: Vec<String>,
    pending: Vec<String>,
}

/// `clamp deploy [--yes] [--dry-run]` in the current folder.
pub fn command(args: &[String]) -> Result<u8, String> {
    let mut options = Options::default();
    for arg in args {
        match arg.as_str() {
            "--yes" | "-y" => options.yes = true,
            "--dry-run" => options.dry_run = true,
            other => return Err(format!("unknown deploy option {other}")),
        }
    }
    let root = std::env::current_dir().map_err(|error| format!("cannot read folder: {error}"))?;
    let release = crate::make::stamp(crate::make::now());
    let mut runner: Box<dyn Runner> = if options.dry_run {
        Box::new(DryRun)
    } else {
        Box::new(System)
    };
    deploy(&root, &options, runner.as_mut(), &release, &mut confirm)?;
    Ok(0)
}

/// Asks on the terminal; anything but `y`/`yes` declines.
fn confirm() -> Result<bool, String> {
    if !io::stdin().is_terminal() {
        return Err("refusing to deploy without confirmation; pass --yes".into());
    }
    print!("Deploy this release? [y/N] ");
    io::stdout().flush().map_err(|error| error.to_string())?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read answer: {error}"))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// The whole flow. `release` names the new `releases/<release>` folder.
fn deploy(
    root: &Path,
    options: &Options,
    runner: &mut dyn Runner,
    release: &str,
    approve: &mut dyn FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let target = Target::load(root)?;
    let plan = plan(root, &target, runner)?;
    println!("{}", plan.describe(&target));
    if options.dry_run {
        println!("Dry run: the apply commands below are printed, not run.");
    } else if !options.yes && !approve()? {
        return Err("deploy cancelled".into());
    }
    apply(&target, &plan, runner, release)
}

impl Target {
    fn load(root: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(root.join("deploy.toml"))
            .map_err(|error| format!("cannot read deploy.toml: {error}"))?;
        let config = Config::parse(&text);
        let get = |key: &str, allowed: fn(char) -> bool| -> Result<Option<String>, String> {
            match config.get(key) {
                None | Some("") => Ok(None),
                // Values end up in remote shell commands and ssh arguments.
                Some(value) if value.starts_with('-') || !value.chars().all(allowed) => Err(
                    format!("deploy.toml: {key} = {value:?} has unsafe characters"),
                ),
                Some(value) => Ok(Some(value.to_owned())),
            }
        };
        let need = |key: &str, allowed: fn(char) -> bool| {
            get(key, allowed)?.ok_or_else(|| format!("deploy.toml: {key} is required"))
        };
        let name = |c: char| c.is_ascii_alphanumeric() || "_.@-".contains(c);
        let path = |c: char| c.is_ascii_alphanumeric() || "_./-".contains(c);
        let url = |c: char| c.is_ascii_graphic() && !"'\"\\`$".contains(c);
        let target = Self {
            host: need("host", name)?,
            path: need("path", path)?,
            binary: need("binary", |c| c.is_ascii_alphanumeric() || "_-".contains(c))?,
            service: need("service", name)?,
            health_url: need("health_url", url)?,
            queue_service: get("queue_service", name)?,
            scheduler_service: get("scheduler_service", name)?,
            target: get("target", name)?,
        };
        if !target.path.starts_with('/') || target.path.contains("..") {
            return Err("deploy.toml: path must be absolute, without `..`".into());
        }
        if !target.health_url.starts_with("http://") && !target.health_url.starts_with("https://") {
            return Err("deploy.toml: health_url must be an http(s) URL".into());
        }
        Ok(target)
    }

    /// Runs `script` on the host through its login shell.
    fn ssh(&self, runner: &mut dyn Runner, script: &str) -> Result<String, String> {
        let mut args: Vec<String> = SSH_OPTIONS.map(String::from).to_vec();
        args.extend([self.host.clone(), script.to_owned()]);
        runner.run("ssh", &args)
    }

    /// `path/current` now points at `release` (a `releases/...` folder).
    fn swap(&self, runner: &mut dyn Runner, release: &str) -> Result<String, String> {
        let path = &self.path;
        // `mv -T` renames over the old link in one step, so `current` always resolves.
        self.ssh(
            runner,
            &format!(
                "ln -sfn {release} {path}/current.new && mv -Tf {path}/current.new {path}/current"
            ),
        )
    }

    fn restart(&self, runner: &mut dyn Runner) -> Result<String, String> {
        let units = [
            Some(&self.service),
            self.queue_service.as_ref(),
            self.scheduler_service.as_ref(),
        ];
        let units: Vec<&str> = units.into_iter().flatten().map(String::as_str).collect();
        // `-n`: fail instead of waiting for a password nobody can type.
        self.ssh(
            runner,
            &format!("sudo -n systemctl restart {}", units.join(" ")),
        )
    }
}

/// Builds the release and reads what runs on the host. Changes nothing remote.
fn plan(root: &Path, target: &Target, runner: &mut dyn Runner) -> Result<Plan, String> {
    let git = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    if !runner
        .run("git", &git(&["status", "--porcelain"]))?
        .trim()
        .is_empty()
    {
        return Err("the working tree has uncommitted changes; commit or stash them first".into());
    }
    let revision = runner
        .run("git", &git(&["rev-parse", "--short", "HEAD"]))?
        .trim()
        .to_owned();
    if !revision.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("unexpected git revision {revision:?}"));
    }
    let mut build = git(&["build", "--release"]);
    let mut binary = root.join("target");
    if let Some(triple) = &target.target {
        build.extend(["--target".into(), triple.clone()]);
        binary.push(triple);
    }
    // shortcut: assumes the default target folder; read `cargo metadata` when CARGO_TARGET_DIR matters.
    binary.extend(["release", &target.binary]);
    runner.run("cargo", &build)?;

    let path = &target.path;
    let current = target.ssh(runner, &format!("readlink {path}/current || true"))?;
    let current = Some(current.trim().to_owned()).filter(|current| !current.is_empty());
    let current_revision = match &current {
        Some(current) => Some(
            target
                .ssh(runner, &format!("cat {current}/REVISION || true"))?
                .trim()
                .to_owned(),
        ),
        None => None,
    };

    let missing_keys = match fs::read_to_string(root.join(".env.example")) {
        Ok(example) => {
            // `cut` sends key names only; values never leave the host.
            let remote = target.ssh(
                runner,
                &format!("cut -d= -f1 {path}/shared/.env 2>/dev/null || true"),
            )?;
            let remote: BTreeSet<&str> = remote
                .lines()
                .map(|line| line.trim().trim_start_matches("export ").trim())
                .collect();
            let local = Config::parse(&example);
            let mut keys: Vec<String> = local
                .keys()
                .into_iter()
                .filter(|key| !remote.contains(key))
                .map(str::to_owned)
                .collect();
            keys.sort();
            keys
        }
        Err(_) => Vec::new(),
    };

    let local = local_migrations(root);
    let ran: BTreeSet<String> = match (&current, local.is_empty()) {
        (Some(current), false) => target
            .ssh(
                runner,
                &format!(
                    "cd {path}/shared && {current}/{} migrate:status",
                    target.binary
                ),
            )?
            .lines()
            .filter_map(|line| line.strip_prefix("Ran"))
            .filter_map(|rest| rest.split_whitespace().next().map(str::to_owned))
            .collect(),
        _ => BTreeSet::new(),
    };
    let pending = local
        .into_iter()
        .filter(|name| !ran.contains(name))
        .collect();
    Ok(Plan {
        revision,
        binary,
        current,
        current_revision,
        missing_keys,
        pending,
    })
}

/// Migration names as `migration_name(file!())` gives them: file stems, sorted.
fn local_migrations(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join("app/database/migrations"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let stem = path.file_stem()?.to_str()?.to_owned();
            (path.extension()? == "rs" && stem != "mod").then_some(stem)
        })
        .collect();
    names.sort();
    names
}

impl Plan {
    fn describe(&self, target: &Target) -> String {
        let mut text = format!(
            "Deploy plan for {} ({})\n  release:    {}\n  running:    {}\n",
            target.host,
            target.path,
            self.revision,
            match (&self.current, &self.current_revision) {
                (Some(current), Some(revision)) if !revision.is_empty() =>
                    format!("{revision} in {current}"),
                (Some(current), _) => current.clone(),
                (None, _) => "nothing (first deploy)".into(),
            }
        );
        let list = |items: &[String]| {
            if items.is_empty() {
                "none".into()
            } else {
                items.join(", ")
            }
        };
        text += &format!("  migrations: {}\n", list(&self.pending));
        text += &format!(
            "  missing config keys on the host: {}\n",
            list(&self.missing_keys)
        );
        let mut units = vec![target.service.as_str()];
        units.extend(target.queue_service.as_deref());
        units.extend(target.scheduler_service.as_deref());
        text += &format!(
            "  restart:    {}\n  verify:     {}",
            units.join(", "),
            target.health_url
        );
        text
    }
}

/// Uploads, migrates, swaps, restarts and verifies; rolls back on failure
/// after the swap. A failure before the swap leaves `current` untouched.
fn apply(
    target: &Target,
    plan: &Plan,
    runner: &mut dyn Runner,
    release: &str,
) -> Result<(), String> {
    let path = &target.path;
    let folder = format!("{path}/releases/{release}");
    target.ssh(runner, &format!("mkdir -p {folder} {path}/shared"))?;
    let mut scp: Vec<String> = SSH_OPTIONS.map(String::from).to_vec();
    scp.extend([
        plan.binary.display().to_string(),
        format!("{}:{folder}/{}", target.host, target.binary),
    ]);
    runner.run("scp", &scp)?;
    target.ssh(
        runner,
        &format!("echo {} > {folder}/REVISION", plan.revision),
    )?;
    if !plan.pending.is_empty() {
        target.ssh(
            runner,
            &format!("cd {path}/shared && {folder}/{} migrate", target.binary),
        )?;
    }
    target.swap(runner, &folder)?;
    let verified = target.restart(runner).and_then(|_| {
        target.ssh(
            runner,
            &format!(
                "curl -fsS -o /dev/null --max-time 5 --retry 10 --retry-delay 2 --retry-all-errors '{}'",
                target.health_url
            ),
        )
    });
    let Err(error) = verified else {
        println!("Deployed {} to {} as {folder}", plan.revision, target.host);
        return Ok(());
    };
    let Some(previous) = &plan.current else {
        return Err(format!(
            "verify failed ({error}); no previous release to roll back to"
        ));
    };
    // Migrations are not reverted: they must stay compatible with the previous release.
    target.swap(runner, previous)?;
    target.restart(runner)?;
    Err(format!(
        "verify failed ({error}); rolled back to {previous}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records each command line and answers from a script: the first entry
    /// whose needle the line contains wins; unmatched commands print nothing.
    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
        replies: Vec<(&'static str, Result<&'static str, &'static str>)>,
    }

    impl Runner for Fake {
        fn run(&mut self, program: &str, args: &[String]) -> Result<String, String> {
            let line = format!("{program} {}", args.join(" "));
            self.log.push(line.clone());
            match self
                .replies
                .iter()
                .find(|(needle, _)| line.contains(needle))
            {
                Some((_, reply)) => reply.map(str::to_owned).map_err(str::to_owned),
                None => Ok(String::new()),
            }
        }
    }

    const TOML: &str = "host = \"deploy@app.example.com\"\npath = \"/srv/app\"\nbinary = \"site\"\nservice = \"site.service\"\nqueue_service = \"site-queue.service\"\nhealth_url = \"http://127.0.0.1:8080/health\"\n";

    fn project(toml: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("clamp-deploy-{}-{unique}", std::process::id()));
        fs::create_dir_all(root.join("app/database/migrations")).unwrap();
        fs::write(root.join("deploy.toml"), toml).unwrap();
        fs::write(root.join(".env.example"), "APP_KEY=\nDATABASE_URL=\n").unwrap();
        for file in [
            "mod.rs",
            "2026_01_01_000000_create_posts.rs",
            "2026_02_01_000000_add_slug_to_posts.rs",
        ] {
            fs::write(root.join("app/database/migrations").join(file), "").unwrap();
        }
        root
    }

    fn fake() -> Fake {
        Fake {
            replies: vec![
                ("rev-parse", Ok("abc123\n")),
                ("readlink", Ok("/srv/app/releases/2026_01_01_000000\n")),
                ("cat /srv/app/releases", Ok("0ld\n")),
                ("cut -d=", Ok("APP_KEY\nexport OTHER\n")),
                (
                    "migrate:status",
                    Ok(
                        "Ran      2026_01_01_000000_create_posts (batch 1)\nPending  2026_02_01_000000_add_slug_to_posts\n",
                    ),
                ),
            ],
            ..Fake::default()
        }
    }

    fn run(root: &Path, runner: &mut Fake) -> Result<(), String> {
        let options = Options {
            yes: true,
            dry_run: false,
        };
        deploy(root, &options, runner, "2026_12_02_120000", &mut || {
            panic!("--yes skips the prompt")
        })
    }

    /// Short labels for the log, so order assertions read like the flow.
    fn steps(log: &[String]) -> Vec<&'static str> {
        let labels = [
            ("git status", "dirty?"),
            ("rev-parse", "revision"),
            ("cargo build", "build"),
            ("readlink", "current"),
            ("/REVISION ||", "current revision"),
            ("cut -d=", "config keys"),
            ("migrate:status", "migrations"),
            ("mkdir", "mkdir"),
            ("scp ", "upload"),
            ("> /srv/app/releases", "write revision"),
            (" migrate", "migrate"),
            ("ln -sfn", "swap"),
            ("systemctl restart", "restart"),
            ("curl", "verify"),
        ];
        log.iter()
            .map(|line| {
                labels
                    .iter()
                    .find(|(needle, _)| line.contains(needle))
                    .map_or("?", |(_, label)| *label)
            })
            .collect()
    }

    #[test]
    fn deploys_in_plan_apply_verify_order() {
        let root = project(TOML);
        let mut runner = fake();
        run(&root, &mut runner).unwrap();
        assert_eq!(
            steps(&runner.log),
            [
                "dirty?",
                "revision",
                "build",
                "current",
                "current revision",
                "config keys",
                "migrations",
                "mkdir",
                "upload",
                "write revision",
                "migrate",
                "swap",
                "restart",
                "verify"
            ]
        );
        for line in runner
            .log
            .iter()
            .filter(|line| line.starts_with("ssh") || line.starts_with("scp"))
        {
            assert!(
                line.contains("-o BatchMode=yes -o StrictHostKeyChecking=yes"),
                "{line}"
            );
        }
        assert!(runner.log[8].ends_with(
            "target/release/site deploy@app.example.com:/srv/app/releases/2026_12_02_120000/site"
        ));
        assert!(runner.log[11].contains(
            "ln -sfn /srv/app/releases/2026_12_02_120000 /srv/app/current.new && mv -Tf"
        ));
        assert!(
            runner.log[12].ends_with("sudo -n systemctl restart site.service site-queue.service")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plan_reports_pending_migrations_and_missing_keys_only() {
        let root = project(TOML);
        let target = Target::load(&root).unwrap();
        let plan = plan(&root, &target, &mut fake()).unwrap();
        assert_eq!(plan.pending, ["2026_02_01_000000_add_slug_to_posts"]);
        assert_eq!(plan.missing_keys, ["DATABASE_URL"]);
        assert_eq!(plan.current_revision.as_deref(), Some("0ld"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_verify_rolls_back_to_the_previous_release() {
        let root = project(TOML);
        let mut runner = fake();
        runner
            .replies
            .insert(0, ("curl", Err("ssh failed (exit status: 22)")));
        let error = run(&root, &mut runner).unwrap_err();
        assert!(
            error.contains("rolled back to /srv/app/releases/2026_01_01_000000"),
            "{error}"
        );
        let tail = &steps(&runner.log)[11..];
        assert_eq!(tail, ["swap", "restart", "verify", "swap", "restart"]);
        assert!(
            runner.log[14]
                .contains("ln -sfn /srv/app/releases/2026_01_01_000000 /srv/app/current.new")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_migration_never_swaps() {
        let root = project(TOML);
        let mut runner = fake();
        runner
            .replies
            .insert(0, ("120000/site migrate", Err("ssh failed")));
        assert!(run(&root, &mut runner).is_err());
        assert_eq!(steps(&runner.log).last(), Some(&"migrate"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn first_deploy_runs_all_migrations_and_cannot_roll_back() {
        let root = project(TOML);
        let mut runner = Fake {
            replies: vec![("rev-parse", Ok("abc123")), ("curl", Err("down"))],
            ..Fake::default()
        };
        let error = run(&root, &mut runner).unwrap_err();
        assert!(error.contains("no previous release"), "{error}");
        assert!(
            !runner
                .log
                .iter()
                .any(|line| line.contains("migrate:status"))
        );
        assert_eq!(
            steps(&runner.log)
                .iter()
                .filter(|step| **step == "swap")
                .count(),
            1
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn refuses_dirty_trees_unreachable_hosts_and_bad_config() {
        let root = project(TOML);
        let mut runner = Fake {
            replies: vec![("git status", Ok(" M src/main.rs\n"))],
            ..Fake::default()
        };
        assert!(run(&root, &mut runner).unwrap_err().contains("uncommitted"));
        assert_eq!(runner.log.len(), 1);

        // An unknown host key makes ssh exit 255: nothing after the first ssh call runs.
        let mut runner = Fake {
            replies: vec![
                ("rev-parse", Ok("abc")),
                ("readlink", Err("ssh failed (exit status: 255)")),
            ],
            ..Fake::default()
        };
        assert!(run(&root, &mut runner).is_err());
        assert_eq!(steps(&runner.log).last(), Some(&"current"));

        let mut runner = Fake::default();
        for bad in [
            TOML.replace("deploy@app.example.com", "-oProxyCommand=sh"),
            TOML.replace("/srv/app", "srv/app"),
            TOML.replace("site.service", "site; reboot"),
            TOML.replace("http://127.0.0.1:8080/health", "http://x/'$(id)'"),
            TOML.replace("service = \"site.service\"\n", ""),
        ] {
            fs::write(root.join("deploy.toml"), bad).unwrap();
            assert!(run(&root, &mut runner).is_err());
        }
        fs::remove_file(root.join("deploy.toml")).unwrap();
        assert!(run(&root, &mut runner).unwrap_err().contains("deploy.toml"));
        assert!(
            runner.log.is_empty(),
            "bad config runs nothing: {:?}",
            runner.log
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn printed_commands_quote_remote_scripts() {
        let args = ["host".to_owned(), "curl 'http://x'".to_owned()];
        assert_eq!(
            shell_line("ssh", &args),
            r"ssh host 'curl '\''http://x'\'''"
        );
    }

    #[test]
    fn dry_run_runs_nothing_and_needs_no_confirmation() {
        let root = project(TOML);
        let options = Options {
            yes: false,
            dry_run: true,
        };
        deploy(&root, &options, &mut DryRun, "r1", &mut || {
            panic!("no prompt")
        })
        .unwrap();
        let _ = fs::remove_dir_all(root);
    }
}
