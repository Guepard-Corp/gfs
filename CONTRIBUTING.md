# Contributing to GFS

Thank you for your interest in contributing! Contributions are very welcome. We appreciate first time contributors and we are happy to help you get started.

## Code Contributions
Most of the issues that are open for contributions are tagged with [good first issue](https://github.com/Guepard-Corp/gfs/issues?q=is%3Aopen+is%3Aissue+label%3A%22good%20first%20issue%22)  or [help-welcome](https://github.com/Guepard-Corp/gfs/issues?q=is%3Aopen+is%3Aissue+label%3Ahelp-welcome)

## Contributions we accept
- Fixes or enhancement to existing database encapsulated inside GFS
- New database to connect to or yet unsupported datasources
- New file system support
- Fixes or enhancements

## Standard contribution workflow

1. Fork gfs repository
2. Clone the repository locally
3. Create a branch for your feature/bug fix with the format {YOUR_USERNAME}/{FEATURE/BUG} (e.g. jdoe/postgresql-driver-fix)
4. Make and commit changes.
5. Push your local branch to your fork.
6. Submit a Pull Request so that we can review your changes.
7. [Link an existing Issue](https://docs.github.com/en/issues/tracking-your-work-with-issues/using-issues/linking-a-pull-request-to-an-issue) that doesn't include the needs triage label to your Pull Request. Pull requests without an issue attached take longer to review.
8. Write a PR title and description that follows our Pull Request template.
9. A GFS maintainer will trigger the CI tests for you and review the code.
10. Review and respond to feedback and questions by GFS maintainers.
11. Merge the contribution.

## Checking Windows before CI does

The `windows-latest` and `macos-latest` jobs in `.github/workflows/pr.yml` are skipped when the repository variable `HOSTED_RUNNERS_AVAILABLE` is `false`, and then a pull request gets no Windows run at all. Two local checks cover part of what that job would catch.

**Lints for the Windows target, from Linux or macOS.** Use clippy, not `cargo check`: an import or variable that only Windows leaves unused still compiles, and only the lint fails.

```sh
rustup target add x86_64-pc-windows-msvc --toolchain 1.93.1   # once; the version rust-toolchain.toml pins
cargo clippy --locked -p gfs-domain --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```

- This works for crates without C build scripts: `gfs-config`, `gfs-domain`, `gfs-storage-apfs`, `gfs-storage-btrfs`, `gfs-storage-file` and `gfs-website`. The others compile C code for the target (`ring`, `libsqlite3-sys`) and need the MSVC toolchain, so check them on Windows.
- On macOS with Homebrew's Rust installed, the `rustc` on `PATH` is not the pinned one and the check fails with `can't find crate for core`. Put the pinned toolchain first and keep the system directories, which build scripts need for `cc`:
  `PATH="$HOME/.rustup/toolchains/1.93.1-aarch64-apple-darwin/bin:/usr/bin:/bin:/usr/sbin:/sbin" cargo clippy ...`
  `rustup target list --installed` reports the default toolchain, not the pinned one, so it is no proof the target is there.

**Tests on Windows.** Only a Windows machine runs them. CI runs `cargo build --locked`, then `cargo test --locked -- --skip clickhouse --skip postgres`. A test that drives a POSIX shell on the host stands in for the shell of a Linux instance, so it is `#[cfg(unix)]` rather than ported.

**Line endings.** `.gitattributes` checks text files out with LF on every platform, because SQL files are compiled into the binary with `include_str!`. A checkout made before it with `core.autocrlf=true` keeps its CRLF files until they are written again: `git read-tree --empty && git reset --hard HEAD` does that, and discards uncommitted changes.

## Releases

Merged changes accumulate on `main` and ship together, about every four weeks. A merged pull request does not get a release of its own.

**Grouped release.** Run the `Release` workflow on `main`:

1. With `candidate` ticked. It publishes `X.Y.0-rc.1`: binaries, images and a GitHub pre-release. The installer keeps serving the current release, and the version on `main` does not change.
2. Download the candidate from its release page and test it. Merge only fixes until the release; after a fix, publish the next candidate.
3. With `candidate` unticked. It publishes `X.Y.0` from `main`, and the installer serves it once its binaries are uploaded. The run summary lists what changed since the last candidate. The workflow refuses a major or minor release that had no candidate.

**Urgent fix.** Only a security flaw, data loss or a broken installation ships outside this rhythm, as a patch release that contains nothing but the fix:

1. Create `release/X.Y` from the last tag, `vX.Y.Z`.
2. Open a pull request with the fix against `release/X.Y`, and another against `main`.
3. Run the `Release` workflow on `release/X.Y` with `patch`.

A workflow run uses the files of its branch. A branch made from `v0.8.1` or earlier first needs the current ones: `git checkout origin/main -- .github`.

## A good starting point for contributing to open source projects
- [first-contributions](https://github.com/firstcontributions/first-contributions): is a hands-on tutorial that walks you through contributions workflow on GitHub.