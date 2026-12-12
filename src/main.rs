use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Err = Box<dyn std::error::Error>;

const IMAGE: &str = "hakobune:latest";
const PROJECT_FILE: &str = ".hakobune/Containerfile";

// Root inside the VM: virtiofs ownership mapping can't get in the way, and
// the VM is the sandbox anyway.
const CONTAINERFILE: &str = r#"FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git ripgrep \
 && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://claude.ai/install.sh | bash
ENV PATH=/root/.local/bin:$PATH
"#;

// Forwarded by bare name so secrets never show up in argv.
const FORWARD_ENV: &[&str] = &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "TERM", "COLORTERM"];

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    eprintln!(
        "hakobune [--update] [--shell] [--cpus 4] [--memory 4G] [--] [claude args...]\n\n\
         Runs Claude Code in an Apple `container` VM with the current directory mounted.\n  \
           --update    rebuild the image without cache (new Claude Code and packages)\n  \
           --shell     open bash in the VM instead of claude\n\n\
         To add a toolchain, create .hakobune/Containerfile in the project, starting\n\
         with `FROM hakobune:latest`. Editing it triggers a rebuild.\n\n\
         Run it from the root of a git repo.\n\
         .git is mounted read-only; commit on the host. Login state persists in\n\
         ~/.hakobune/config. ANTHROPIC_API_KEY and CLAUDE_CODE_OAUTH_TOKEN are\n\
         forwarded when set."
    );
}

fn run() -> Result<(), Err> {
    let mut update = false;
    let mut shell = false;
    let mut cpus = "4".to_string();
    let mut memory = "4G".to_string();
    let mut claude_args: Vec<String> = Vec::new();

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--update" => update = true,
            "--shell" => shell = true,
            "--cpus" => cpus = it.next().ok_or("--cpus needs a value")?,
            "--memory" => memory = it.next().ok_or("--memory needs a value")?,
            "-h" | "--help" => {
                usage();
                return Ok(());
            }
            "--" => claude_args.extend(it.by_ref()),
            // First arg we don't know: it and the rest belong to claude.
            _ => {
                claude_args.push(a);
                claude_args.extend(it.by_ref());
            }
        }
    }

    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?);
    let state = home.join(".hakobune");
    let config = state.join("config");
    std::fs::create_dir_all(&config)?;
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_str().ok_or("current directory is not UTF-8")?;

    // Mounted read-only below: a hook or config written in the VM would run on
    // the host. Without a real .git directory here, the VM could create one.
    let git_dir = format!("{cwd}/.git");
    if !std::fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir()) {
        return Err("no .git directory here; run from the root of a git repo (not a worktree), or `git init` first".into());
    }

    ensure_system()?;
    if update || !have_image(IMAGE)? {
        build_base(&state, update)?;
    }
    let image = project_image(Path::new(cwd), update)?.unwrap_or_else(|| IMAGE.to_string());

    // No tty when piped, so `echo ... | hakobune -p` works.
    let tty = std::io::stdin().is_terminal().then_some("--tty");
    let mount = format!("{cwd}:{cwd}");
    let config = format!("{}:/config", config.display());
    let git_ro = format!("type=bind,source={git_dir},target={git_dir},readonly");
    let forwarded_env = FORWARD_ENV
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .flat_map(|name| ["--env", name]);
    let program = if shell { "bash" } else { "claude" };

    let err = container()
        .args(["run", "--rm", "--interactive"])
        .args(tty)
        .args(["--cpus", &cpus, "--memory", &memory])
        // Same path inside as outside, so paths claude prints are valid on the host.
        .args(["--volume", &mount, "--workdir", cwd])
        .args(["--mount", &git_ro])
        // Login state lives on the host and survives the throwaway container.
        .args(["--volume", &config])
        .args(["--env", "CLAUDE_CONFIG_DIR=/config"])
        // Lets --dangerously-skip-permissions run as root.
        .args(["--env", "IS_SANDBOX=1"])
        // An update inside the container is lost on exit. Use --update.
        .args(["--env", "DISABLE_AUTOUPDATER=1"])
        .args(forwarded_env)
        .args([image.as_str(), program])
        .args(&claude_args)
        // exec so signals and the exit code are claude's, not ours.
        .exec();
    Err(err.into())
}

fn container() -> Command {
    Command::new("container")
}

fn ensure_system() -> Result<(), Err> {
    let up = container()
        .args(["system", "status"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            format!("cannot run `container` ({e}); install it from https://github.com/apple/container/releases")
        })?
        .success();
    if !up {
        check(container().args(["system", "start", "--enable-kernel-install"]))?;
    }
    Ok(())
}

fn have_image(tag: &str) -> Result<bool, Err> {
    let out = container().args(["image", "list", "--quiet"]).output()?;
    // ends_with: the listing may carry a registry prefix. A miss only costs a cached build.
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim().ends_with(tag)))
}

fn build_base(state: &Path, no_cache: bool) -> Result<(), Err> {
    let ctx = state.join("build");
    std::fs::create_dir_all(&ctx)?;
    let file = ctx.join("Containerfile");
    std::fs::write(&file, CONTAINERFILE)?;
    build(IMAGE, &file, &ctx, no_cache)
}

/// Builds the project's own image if it has a Containerfile, and returns its tag.
fn project_image(project: &Path, update: bool) -> Result<Option<String>, Err> {
    let file = project.join(PROJECT_FILE);
    if !file.try_exists()? {
        return Ok(None);
    }

    // One tag per project, so projects can't pick up each other's image.
    let mut hasher = DefaultHasher::new();
    project.hash(&mut hasher);
    let tag = format!("hakobune-project:{:016x}", hasher.finish());

    // Always build: the layer cache notices a new base image or an edited file.
    // Context is .hakobune/, so target/ and friends aren't sent to the builder.
    build(&tag, &file, &project.join(".hakobune"), update)?;
    Ok(Some(tag))
}

fn build(tag: &str, file: &Path, ctx: &Path, no_cache: bool) -> Result<(), Err> {
    let no_cache = no_cache.then_some("--no-cache");
    check(
        container()
            .args(["build", "--tag", tag])
            .arg("--file")
            .arg(file)
            .args(no_cache)
            .arg(ctx)
            // Keep stdout for claude, so `hakobune -p ... | jq` works.
            // Not --quiet: it hangs in container 1.5.0.
            .stdout(std::io::stderr()),
    )
}

fn check(cmd: &mut Command) -> Result<(), Err> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("{cmd:?} failed: {status}").into());
    }
    Ok(())
}
