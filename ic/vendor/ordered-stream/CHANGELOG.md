# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 0.2.1 - 2026-12-20

This is the first release since the crate and its history moved from
[danieldg/ordered-stream](https://github.com/danieldg/ordered-stream) to
[z-galaxy/ordered-stream](https://github.com/z-galaxy/ordered-stream).

Version 0.2.1 uses the 2024 edition and needs Rust 1.85 or later. A project that has to build with
an older Rust can keep 0.2.0 in its `Cargo.lock` with
`cargo update -p ordered-stream --precise 0.2.0`. Of zbus's users, only those on zbus 3.10 to 5.12
can be affected, as zbus 5.13 and later need Rust 1.85 already.

### 👷 CI
- Add a workflow to release with release-plz.
- Lint the commit messages of pull requests with commitlint.
- Build, lint and test in CI.
- Fix the warnings of clippy.

### ♻️ Changed
- Configure codespell, as the other z-galaxy repositories do.
- Add an EditorConfig file, as the other z-galaxy repositories have.
- Point the repository URL at z-galaxy.
- Format the code with the rustfmt options of z-galaxy.

### 📦 Dependencies
- Commit Cargo.lock, for CI to build with locked dependencies.
- Move to the 2024 edition, which needs Rust 1.85.

### 📝 Documentation
- Require a green light on an issue before external pull requests.
- Give the README the header of the other z-galaxy crates.
- Add a pull request template that points at the contribution guide.
- Add a contribution guide.
- Add a sponsor button for the maintainer.

### 🐛 Fixed
- Build without std, as a `no_std` crate should, by taking futures-core without its default
  features. A dependent that relied on ordered-stream to enable those features has to enable them
  itself.
- Fix `Join::position_hint` ignoring the first stream while the second one has an item waiting,
  which could make it report a position beyond the first stream's next item.
  ([danieldg/ordered-stream#16](https://github.com/danieldg/ordered-stream/pull/16))

### ⚙️ Other
- 📦️ Leave the tooling of the repository out of the package.
- 🔨 Add git hooks that check the formatting and run clippy.
- 🤖 Configure Renovate to update Cargo dependencies and GitHub Actions.
- ✏️ Fix the typo in the name of a test of JoinMultiple.
- 📦️ Put the crate in the asynchronous category of crates.io.
- 🙈 Ignore what the other z-galaxy repositories ignore.
