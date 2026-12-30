# hakobune

hakobune runs Claude Code in a Linux VM on your Mac, using Apple's [container](https://github.com/apple/container) tool. The VM sees only the current directory and its own Claude login, and `.git` is mounted read-only.

- Every session gets a fresh VM. Only your project files and the Claude login survive it.
- `.git` is read-only. Claude edits, you commit.
- Your own `~/.claude` stays out of the VM.
- Each project can bring its own toolchain.
- Separate Claude configs (`-C work`) and reusable system prompts (`-P review`).
- About 400 lines of Rust, no dependencies.

## What does hako protect you against?

- **Prompt injection reaching your Mac.** Claude can still be tricked, but only inside the VM. Your SSH keys, browser data and other projects aren't there.
- **Exploits.** Code in the VM would have to break out of it first, which normally takes a Linux kernel exploit and then one for Apple's hypervisor.

## What doesn't it protect you against?

- **Data leaving over the network.** The VM has full internet access, so anything in it can be sent out, including your code and Claude login.
- **Malicious files in your project.** Claude can write to the folder, and whatever you run from it later runs on your Mac. That includes gitignored files and Git hooks kept in the repo, like Husky's.

## Install

You need a Mac with Apple silicon, macOS 26 or later, [container](https://github.com/apple/container/releases), and Rust 1.85 or later.

```sh
cargo install --git https://github.com/guidobattiston/hakobune
```

Then run `hako` from the root of a git repo. The first run builds the image, and you log in once with `/login`. See `hako --help` for all options.

## Usage

Run `hako` from the root of a git repo. To add a toolchain, put a Containerfile in `.hakobune/`; see `examples/rust`.

To add your own instructions to Claude's system prompt, put them in `~/.hakobune/prompts/NAME.md` and pass `-P NAME`, once per prompt.
