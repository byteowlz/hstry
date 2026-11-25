# hstry justfile (Rust workspace)

# Default recipe - show help
default:
    @just --list

# === Development ===

# Install all binaries
install:
    cargo install --path .

# Install all binaries from workspace
install-all:
    @for crate in $(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.targets[] | .kind[] == "bin") | .manifest_path | split("/") | .[-2]'); do \
        echo "Installing $crate..."; \
        cargo install --path crates/$crate; \
    done
    @if command -v hstry >/dev/null 2>&1; then \
        echo "Updating adapters..."; \
        hstry adapters update; \
    fi

# Install a specific crate
install-crate CRATE:
    cargo install --path crates/{{CRATE}}

# Uninstall all binaries
uninstall:
    @for crate in $(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.targets[] | .kind[] == "bin") | .name'); do \
        echo "Uninstalling $crate..."; \
        cargo uninstall $crate 2>/dev/null || true; \
    done

# === Building ===

# Debug build (all crates)
build:
    cargo build --workspace

# Release build (all crates)
build-release:
    cargo build --workspace --release

# Build a specific crate
build-crate CRATE:
    cargo build -p {{CRATE}}

# Build with all features
build-all:
    cargo build --workspace --all-features

# Fast compile check
check:
    cargo check --workspace

# Check a specific crate
check-crate CRATE:
    cargo check -p {{CRATE}}

# Clean build artifacts
clean:
    cargo clean

# === Testing ===

# Run all tests
test:
    cargo test --workspace

# Run tests for a specific crate
test-crate CRATE:
    cargo test -p {{CRATE}}

# Run tests with all features
test-all:
    cargo test --workspace --all-features

# Run tests verbosely
test-v:
    cargo test --workspace -- --nocapture

# Run a specific test
test-one TEST:
    cargo test --workspace {{TEST}}

# Build and test the qualification runner, including its false-green guards.
qualify-test:
    cargo build -p hstry-cli
    cd adapters/pi-durable && bun install --frozen-lockfile
    bun adapters/pi-durable/node_modules/typescript/bin/tsc -p scripts/qualification.tsconfig.json
    bun test scripts/qualify.test.ts

# End-to-end fixture qualification through the real CLI (new JSON report path).
qualify-adapters report: qualify-test
    bun scripts/qualify.ts --report "{{report}}"

# Full qualification: missing native-agent proof is a failing gate, never a pass.
qualify report: qualify-test
    bun scripts/qualify.ts --require-native --report "{{report}}"

# === Code Quality ===

# Format all code
fmt:
    cargo fmt --all

# Check formatting
fmt-check:
    cargo fmt --all -- --check

# Run clippy on all crates
clippy:
    cargo clippy --workspace

# Alias for clippy
lint: clippy lint-rust-ai-guardrails

# Install ast-grep (advanced structural linting)
install-ast-grep:
    cargo install ast-grep --locked

# Rust AI guardrails via ast-grep
lint-rust-ai-guardrails:
    ./scripts/lint/rust-ai-guardrails.sh

# Clippy on a specific crate
clippy-crate CRATE:
    cargo clippy -p {{CRATE}}

# Auto-fix clippy warnings
fix:
    cargo clippy --workspace --fix --allow-dirty

# Run all checks
check-all: fmt-check clippy lint-rust-ai-guardrails test

# === Documentation ===

# Generate docs for all crates
docs:
    cargo doc --workspace --no-deps

# Generate and open docs
docs-open:
    cargo doc --workspace --no-deps --open

# Docs for a specific crate
docs-crate CRATE:
    cargo doc -p {{CRATE}} --no-deps --open

# === Dependencies ===

# Update all dependencies
update:
    cargo update

# Check for outdated dependencies
outdated:
    cargo outdated --workspace

# === Workspace Info ===

# List all crates in workspace
list:
    @cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | "\(.name) (\(.version))"'

# List binary crates
list-bins:
    @cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.targets[] | .kind[] == "bin") | .name'

# List library crates
list-libs:
    @cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.targets[] | .kind[] == "lib") | .name'

# === Release ===

# Release build and show binary sizes
release: build-release
    @echo "Binary sizes:"
    @find target/release -maxdepth 1 -type f -perm +111 ! -name "*.d" -exec ls -lh {} \; 2>/dev/null || true

# Bump the workspace version locally (level = patch | minor | major)
bump level="patch":
    #!/usr/bin/env bash
    set -euo pipefail
    LEVEL="{{level}}"
    CURRENT=$(grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "([^"]+)"/\1/')
    IFS='.' read -r MAJOR MINOR PATCH <<< "$CURRENT"
    case "$LEVEL" in
        major) MAJOR=$((MAJOR + 1)); MINOR=0; PATCH=0 ;;
        minor) MINOR=$((MINOR + 1)); PATCH=0 ;;
        patch) PATCH=$((PATCH + 1)) ;;
        *) echo "Error: level must be patch, minor, or major"; exit 1 ;;
    esac
    NEW="$MAJOR.$MINOR.$PATCH"
    sed -i "s/^version = .*/version = \"$NEW\"/" Cargo.toml
    cargo update --workspace --offline >/dev/null 2>&1 || true
    echo "Bumped version: $CURRENT -> $NEW"
    echo "Review, then 'just release-bump $NEW' to commit, tag, and push."

# Release: bump version, commit, tag, and push
release-bump version:
    #!/usr/bin/env bash
    set -euo pipefail
    VERSION="{{version}}"
    if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        echo "Error: Version must be in format X.Y.Z"
        exit 1
    fi
    echo "Bumping version to $VERSION"
    # Update workspace version
    sed -i "s/^version = .*/version = \"$VERSION\"/" Cargo.toml
    git add Cargo.toml Cargo.lock
    git commit -m "chore: bump version to $VERSION"
    git tag "v$VERSION"
    git push origin main
    git push origin "v$VERSION"
    echo "Release v$VERSION pushed! Workflow will start automatically."

# Check release readiness
release-check:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Checking release readiness..."
    cargo test --workspace --quiet
    cargo clippy --workspace --quiet -- -D warnings
    cargo fmt --all -- --check
    echo "All checks passed!"

# Tag and push a release
release-tag VERSION:
    git tag v{{VERSION}}
    git push --tags

# Set up GitHub secrets for automated releases (requires byt)
setup-secrets:
    byt secrets setup hstry

# Update CHANGELOG for release
changelog version:
    #!/usr/bin/env bash
    set -euo pipefail
    VERSION="{{version}}"
    DATE=$(date +%Y-%m-%d)
    echo "## [$VERSION] - $DATE" > /tmp/changelog_new.md
    echo "" >> /tmp/changelog_new.md
    echo "### Added" >> /tmp/changelog_new.md
    echo "" >> /tmp/changelog_new.md
    echo "### Changed" >> /tmp/changelog_new.md
    echo "" >> /tmp/changelog_new.md
    echo "### Fixed" >> /tmp/changelog_new.md
    cat CHANGELOG.md >> /tmp/changelog_new.md
    mv /tmp/changelog_new.md CHANGELOG.md
    echo "CHANGELOG.md updated for $VERSION"

# === Adapters ===

# Copy latest adapters to config directory (overwrites existing)
update-adapters:
    @mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/hstry/adapters"
    @rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/hstry/adapters/"*
    @cp -r adapters/* "${XDG_CONFIG_HOME:-$HOME/.config}/hstry/adapters/"
    @VERSION=$(grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "([^"]+)"/\1/'); \
        PROTOCOL=$(jq -r .protocol_version adapters/.hstry-adapters.json); \
        jq -n --arg v "$VERSION" --arg p "$PROTOCOL" '{hstry_version: $v, protocol_version: $p}' \
        > "${XDG_CONFIG_HOME:-$HOME/.config}/hstry/adapters/.hstry-adapters.json"
    @echo "Adapters updated in ${XDG_CONFIG_HOME:-$HOME/.config}/hstry/adapters"

# === Web UI and Oqto App ===

# Build the single-file web UI (hstry-api /ui and the Oqto App bundle)
ui-build:
    cd web && bun install --frozen-lockfile && bun run build.ts

# Web UI unit tests plus the Oqto App data path (needs a debug hstry build)
ui-test:
    cargo build -q -p hstry-cli
    cd web && bun install --frozen-lockfile && bun run typecheck && bun test

# Fail if the committed bundles are stale relative to web/
ui-check: ui-build
    git diff --exit-code -- crates/hstry-api/ui/index.html oqto/hstry.oqtoapp/bundle/index.html

# Refresh the vendored Design Studio tokens (review the diff, then ui-build)
ui-tokens studio="http://100.64.0.12:4782":
    curl -fsS "{{studio}}/generated/oqto-web/oqto.css" -o web/vendor/oqto.css
    sha256sum web/vendor/oqto.css

# Copy the hstry Oqto App into a work directory's oqto-apps/
oqto-app-install workdir:
    mkdir -p "{{workdir}}/oqto-apps"
    rm -rf "{{workdir}}/oqto-apps/hstry.oqtoapp"
    cp -R oqto/hstry.oqtoapp "{{workdir}}/oqto-apps/hstry.oqtoapp"
    @echo "Installed to {{workdir}}/oqto-apps/hstry.oqtoapp — publish and approve it in Oqto."
