set positional-arguments
set shell := ["bash", "-euo", "pipefail", "-c"]

# Run formatting, Clippy, and tests locally.
check: check-fast-readonly clippy test

# Build the working checkout through the installed router.
build:
    rroute exec -- cargo build --locked

# Check formatting without modifying source files or building the crate.
check-fast-readonly:
    @checkle run format-check

clippy:
    @checkle run clippy

test:
    @checkle run test

# Run binary unit tests matching a name filter.
test-unit filter:
    cargo nextest run --locked --bin rroute -- "$1"

# Run one integration test target.
test-target target:
    cargo nextest run --locked --test "$1"

# Use the hooks from the worktree where Git invokes them.
install-hooks:
    git config --local core.hooksPath hooks

# Install local validation tools and the staged formatter.
install-quality-tools:
    cargo install --locked checkle --version 0.1.2
    cargo install --locked cargo-nextest --version 0.9.152
    npm install --prefix "$(git rev-parse --git-common-dir)/rroute-tools" --no-save --no-package-lock --ignore-scripts git-format-staged@4.0.2
