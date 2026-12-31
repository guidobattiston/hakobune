use std::fmt::Display;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

type Err = Box<dyn std::error::Error>;

// Images are named in full, the way `container build` stores them. Given a
// short name, `container run` prefers an image built by an older version that
// stored the short name as is, and would keep starting that one after a rebuild.
const REGISTRY: &str = "docker.io/library/";
const IMAGE: &str = "docker.io/library/hakobune:latest";
const PROJECT_DIR: &str = ".hakobune";
const DAY: Duration = Duration::from_secs(24 * 3600);

// Root inside the VM: virtiofs ownership mapping can't get in the way, and
// the VM is the sandbox anyway.
const CONTAINERFILE: &str = r#"FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git ripgrep \
 && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://claude.ai/install.sh -o /tmp/install.sh && bash /tmp/install.sh && rm /tmp/install.sh
ENV PATH=/root/.local/bin:$PATH
"#;

// Copies the profile and login into place, runs claude or bash ("$0"), and
// saves the login back out if this session changed it. Sessions can overlap, so
// an unchanged login may be older than the saved one and must not replace it.
const ENTRY: &str = r#"mkdir -p /config && cp -a /seed/. /config/ \
    && if [ -e /creds/credentials.json ]; then cp /creds/credentials.json /login-at-start; \
       else echo '{}' > /login-at-start; fi \
    && cp /login-at-start /config/.credentials.json \
    || { echo "hako: cannot set up the session; saved login left as is" >&2; exit 1; }
"$0" "$@"
s=$?
if [ -e /config/.credentials.json ]; then
    # Renamed into place, so a session starting now never reads half a file.
    cmp -s /config/.credentials.json /login-at-start \
        || { tmp=$(mktemp -p /creds) && cp /config/.credentials.json "$tmp" \
            && mv "$tmp" /creds/credentials.json; } \
        || echo "hako: login not saved" >&2
# A missing file means /logout. It persists too, unless another session has
# saved a newer login since.
elif cmp -s /creds/credentials.json /login-at-start; then
    printf '{}\n' > /creds/credentials.json && echo "hako: logged out" >&2
fi
exit $s"#;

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
        "hako [--update] [--shell] [-C name] [-P name]... [--cpus 4] [--memory 4G] [--] [claude args...]\n\n\
         Runs Claude Code in an Apple `container` VM with the current directory mounted.\n  \
           --update    rebuild the image without cache (new Claude Code and packages)\n  \
           --shell     open bash in the VM instead of claude\n  \
           -C NAME     use the config in ~/.hakobune/profiles/NAME (default: default)\n  \
           -P NAME     add ~/.hakobune/prompts/NAME.md to Claude's system prompt;\n  \
                       repeat it to add several\n\n\
         To add a toolchain, create .hakobune/Containerfile in the project, starting\n\
         with `FROM hakobune:latest`. Editing it triggers a rebuild.\n\n\
         Run it from the root of a git repo.\n\
         .git and .hakobune are mounted read-only; commit and edit the toolchain on\n\
         the host. Repos with submodules are not supported.\n\n\
         The profile is copied into the VM at start. Only your project files and the\n\
         login outlive a session: /login once, it is kept in\n\
         ~/.hakobune/creds/credentials.json. CLAUDE_CODE_OAUTH_TOKEN and\n\
         ANTHROPIC_API_KEY are forwarded when set and take precedence."
    );
}

struct Options {
    update: bool,
    shell: bool,
    profile: String,
    prompts: Vec<String>,
    cpus: String,
    memory: String,
    claude_args: Vec<String>,
}

fn run() -> Result<(), Err> {
    let options = parse_args()?;

    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?);
    let state = home.join(".hakobune");
    std::fs::create_dir_all(&state)?;
    version_check(&state);

    let seed = profile_dir(&state, &options.profile)?;
    let creds = credentials(&state)?;
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_str().ok_or("current directory is not UTF-8")?;
    let git_dir = format!("{cwd}/.git");
    let project_dir = format!("{cwd}/{PROJECT_DIR}");
    prepare_project(cwd, &git_dir, &project_dir)?;

    ensure_system()?;
    if options.update || !have_image(IMAGE)? {
        build_base(&state, options.update)?;
    }
    let image = project_image(Path::new(cwd), options.update)?.unwrap_or_else(|| IMAGE.to_string());

    // No tty when piped, so `echo ... | hako -p` works.
    let tty = std::io::stdin().is_terminal().then_some("--tty");
    let forwarded_env = FORWARD_ENV.iter().filter(|name| std::env::var_os(name).is_some());
    let program = if options.shell { "bash" } else { "claude" };
    let prompt = if options.shell { None } else { joined_prompt(&state, &options.prompts)? };
    let prompt_mount = prompt.as_ref().map(|dir| ["--mount".to_string(), read_only(dir.display(), "/prompt")]);
    let prompt_args = prompt.as_ref().map(|_| ["--append-system-prompt-file", "/prompt/system-prompt.md"]);

    let err = container()
        .args(["run", "--rm", "--interactive"])
        .args(tty)
        .args(["--cpus", &options.cpus, "--memory", &options.memory])
        // Same path inside as outside, so paths claude prints are valid on the host.
        .args(["--volume", &format!("{cwd}:{cwd}"), "--workdir", cwd])
        .args(["--mount", &read_only(&git_dir, &git_dir)])
        .args(["--mount", &read_only(&project_dir, &project_dir)])
        // The profile is copied in below; writes stay in the throwaway container.
        .args(["--mount", &read_only(seed.display(), "/seed")])
        .args(["--mount", &format!("type=bind,source={},target=/creds", creds.display())])
        .args(prompt_mount.into_iter().flatten())
        .args(["--env", "CLAUDE_CONFIG_DIR=/config"])
        // Lets --dangerously-skip-permissions run as root.
        .args(["--env", "IS_SANDBOX=1"])
        // An update inside the container is lost on exit. Use --update.
        .args(["--env", "DISABLE_AUTOUPDATER=1"])
        .args(forwarded_env.flat_map(|name| ["--env", name]))
        .args([&image, "bash", "-c", ENTRY, program])
        // Before claude's args, so it also works ahead of a subcommand.
        .args(prompt_args.into_iter().flatten())
        .args(&options.claude_args)
        // exec so signals and the exit code are claude's, not ours.
        .exec();
    Err(err.into())
}

fn parse_args() -> Result<Options, Err> {
    let mut options = Options {
        update: false,
        shell: false,
        profile: "default".to_string(),
        prompts: Vec::new(),
        cpus: "4".to_string(),
        memory: "4G".to_string(),
        claude_args: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--update" => options.update = true,
            "--shell" => options.shell = true,
            "-C" | "--config" => options.profile = it.next().ok_or("-C needs a profile name")?,
            "-P" => options.prompts.push(it.next().ok_or("-P needs a prompt name")?),
            "--cpus" => options.cpus = it.next().ok_or("--cpus needs a value")?,
            "--memory" => options.memory = it.next().ok_or("--memory needs a value")?,
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            "--" => options.claude_args.extend(it.by_ref()),
            // First arg we don't know: it and the rest belong to claude.
            _ => {
                options.claude_args.push(a);
                options.claude_args.extend(it.by_ref());
            }
        }
    }
    Ok(options)
}

fn profile_dir(state: &Path, name: &str) -> Result<PathBuf, Err> {
    check_name("profile", name)?;
    let dir = state.join("profiles").join(name);
    if !dir.is_dir() {
        if name != "default" {
            return Err(format!("no profile {name:?}: create the folder {} and put a Claude config there", dir.display()).into());
        }
        std::fs::create_dir_all(&dir)?;
        // Skips the first-run theme dialog, which would otherwise show every time.
        std::fs::write(dir.join(".claude.json"), "{\"hasCompletedOnboarding\":true}\n")?;
    }
    Ok(dir)
}

fn check_name(kind: &str, name: &str) -> Result<(), Err> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(format!("invalid {kind} name {name:?}").into());
    }
    Ok(())
}

fn prepare_project(cwd: &str, git_dir: &str, project_dir: &str) -> Result<(), Err> {
    // Mounted read-only: a hook or config written in the VM would run on
    // the host. Without a real .git directory here, the VM could create one.
    if !is_real_dir(git_dir) {
        return Err("no .git directory here; run from the root of a git repo (not a worktree), or `git init` first".into());
    }
    // A submodule's own .git is a file in the writable project. The VM could point
    // it at a config that runs commands, and `git status` here would obey it.
    // This only protects git run in the root: the VM can still create a new repo in
    // a subfolder, which git obeys once run in there or after `git add` of it.
    if has_submodules(cwd)? {
        return Err("repos with submodules are not supported: the VM could make git run commands on this Mac".into());
    }
    // Also read-only: the VM could swap it for a symlink, and a build would then
    // copy whatever host folder it points to. Created here so the VM can't do it.
    if std::fs::symlink_metadata(project_dir).is_err() {
        std::fs::create_dir(project_dir).map_err(|e| format!("cannot create {project_dir}: {e}"))?;
    }
    if !is_real_dir(project_dir) {
        return Err(format!("{project_dir} must be a real folder, not a symlink or file").into());
    }
    Ok(())
}

fn read_only(source: impl Display, target: &str) -> String {
    format!("type=bind,source={source},target={target},readonly")
}

/// Joins the chosen prompts into one file, since claude keeps only the last
/// --append-system-prompt-file, and returns the folder holding it. The VM sees
/// that folder and not the other prompts.
fn joined_prompt(state: &Path, names: &[String]) -> Result<Option<PathBuf>, Err> {
    // We exec and can't clean up after a session, so drop folders unused for a month.
    let cache = state.join("prompt-cache");
    for e in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
        if age(&e.path()).is_some_and(|age| age > 30 * DAY) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    let prompt_dir = state.join("prompts");
    let mut text = String::new();
    for name in names {
        check_name("prompt", name)?;
        let file = prompt_dir.join(format!("{name}.md"));
        if !file.is_file() {
            return Err(format!("no prompt {name:?}: create the file {}", file.display()).into());
        }
        let part = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        text.push_str(part.trim_end());
        text.push_str("\n\n");
    }
    // Named by content: the same prompts reuse the same folder.
    let dir = cache.join(hash_hex(&text));
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700))?;
    // Renamed into place, so a session starting now never reads half a file.
    // The rename also marks the folder as used.
    let tmp = dir.join(format!(".tmp-{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, dir.join("system-prompt.md"))?;
    Ok(Some(dir))
}

fn age(path: &Path) -> Option<Duration> {
    std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok()?.elapsed().ok()
}

fn hash_hex(value: impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// False for a symlink, even one to a folder.
fn is_real_dir(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Asks the index, which the VM can't write. .gitmodules is an ordinary project file.
fn has_submodules(repo: &str) -> Result<bool, Err> {
    let out = Command::new("git")
        .args(["-C", repo, "ls-files", "--stage"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run `git` ({e})"))?;
    if !out.status.success() {
        return Err(format!("cannot check for submodules: `git ls-files` failed: {}", out.status).into());
    }
    // 160000 is the file mode git gives a submodule.
    Ok(out.stdout.split(|b| *b == b'\n').any(|line| line.starts_with(b"160000 ")))
}

// Checks at most daily and never blocks a run.
fn version_check(state: &Path) {
    let _ = (|| -> Result<(), Err> {
        let cache = state.join("latest-container");
        let fresh = age(&cache).is_some_and(|age| age < DAY);
        if !fresh {
            let out = Command::new("curl")
                .args(["-sI", "--max-time", "2"])
                .arg("https://github.com/apple/container/releases/latest")
                .output()?;
            let head = String::from_utf8_lossy(&out.stdout).into_owned();
            let latest = head
                .split("/releases/tag/")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .ok_or("no tag in response")?;
            std::fs::write(&cache, latest)?;
        }
        let latest = std::fs::read_to_string(&cache)?;
        let latest = latest.trim();
        let out = Command::new("container").arg("--version").output()?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let installed = stdout
            .split_whitespace()
            .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
            .ok_or("no version in output")?;
        if semver(installed) < semver(latest) {
            let warning = format!("hako: container {installed} is installed but {latest} is out; old versions are unreliable (brew upgrade container)");
            if std::io::stderr().is_terminal() {
                eprintln!("\x1b[33m{warning}\x1b[0m");
            } else {
                eprintln!("{warning}");
            }
        }
        Ok(())
    })();
}

fn semver(v: &str) -> (u64, u64, u64) {
    let mut it = v.trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

/// A folder holding the one file that outlives sessions, so a login done in
/// the VM persists. Anything else a session left in it is thrown away. The file
/// itself is only opened in the VM: a session could have made it a symlink, which
/// would lead to a host file here.
fn credentials(state: &Path) -> Result<PathBuf, Err> {
    let dir = state.join("creds");
    std::fs::create_dir_all(&dir)?;
    for e in std::fs::read_dir(&dir)? {
        let e = e?;
        if e.file_name() != "credentials.json" {
            let p = e.path();
            if e.file_type()?.is_dir() {
                std::fs::remove_dir_all(&p)?;
            } else {
                std::fs::remove_file(&p)?;
            }
        }
    }
    Ok(dir)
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
    // Not `image list`: it prints short names, which can't tell our image from
    // an old one stored as plain `hakobune:latest`.
    let out = container().args(["image", "inspect", tag]).stderr(Stdio::null()).output()?;
    // Also look for the name, in case a missing image is not an error. A miss
    // only costs a cached build.
    let short = tag.strip_prefix(REGISTRY).unwrap_or(tag);
    Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).contains(short))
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
    let ctx = project.join(PROJECT_DIR);
    let file = ctx.join("Containerfile");
    if !file.try_exists()? {
        return Ok(None);
    }

    // One tag per project, so projects can't pick up each other's image.
    let tag = format!("{REGISTRY}hakobune-project:{}", hash_hex(project));

    // Always build: the layer cache notices a new base image or an edited file.
    // Context is .hakobune/, so target/ and friends aren't sent to the builder.
    build(&tag, &file, &ctx, update)?;
    Ok(Some(tag))
}

fn build(tag: &str, file: &Path, ctx: &Path, no_cache: bool) -> Result<(), Err> {
    // Builds cold-starting the buildkit VM can hit the XPC timeout.
    eprintln!("hako: starting builder...");
    check(container().args(["builder", "start"]))?;
    eprintln!("hako: building {tag}...");
    let no_cache = no_cache.then_some("--no-cache");
    // The progress UI needs a tty; stay plain when piped.
    let progress = (!std::io::stderr().is_terminal()).then_some("--progress=plain");
    check(
        container()
            .args(["build", "--tag", tag])
            .args(progress)
            .arg("--file")
            .arg(file)
            .args(no_cache)
            .arg(ctx)
            // Keep stdout for claude, so `hako -p ... | jq` works.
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
