# Justfile following the pop-os/cosmic-applet-template conventions.
# https://github.com/pop-os/cosmic-applet-template
#
# The template generates its desktop/metainfo files with `xdgen`; this project
# keeps them hand-written under data/, so the codegen steps are omitted. The
# relocatable `rootdir`/`prefix` install layout is kept so packagers can place
# files wherever they need.

name := 'cosmic-ext-net-info'
appid := 'io.github.AnyookDev.cosmic-ext-net-info'

# Relocatable install prefix. Defaults to a system install under /usr;
# for a user-local install run:  just rootdir="$HOME" prefix=.local install
rootdir := ''
prefix := '/usr'

# Installation paths (shared between install and uninstall)
base-dir := absolute_path(clean(rootdir / prefix))
cargo-target-dir := env('CARGO_TARGET_DIR', 'target')

bin-src := cargo-target-dir / 'release' / name
bin-dst := base-dir / 'bin' / name
desktop-dst := base-dir / 'share' / 'applications' / appid + '.desktop'
# AppStream 1.x reads share/metainfo. (The upstream template still writes to
# share/appdata, the deprecated location; we use the current one.)
metainfo-dst := base-dir / 'share' / 'metainfo' / appid + '.metainfo.xml'
icon-dst := base-dir / 'share' / 'icons' / 'hicolor' / 'scalable' / 'apps' / appid + '.svg'

# Default recipe
default: build-release

# Compile with the debug profile
build-debug *args:
    cargo build {{args}}

# Compile with the release profile
build-release *args: (build-debug '--release' args)

# Run clippy
check:
    cargo clippy --all-targets

# Run the applet with useful logging
run:
    RUST_LOG=cosmic_ext_net_info=info,libcosmic=warn,cosmic::applet=debug cargo run

# Run the test suite
test:
    cargo test

# Format the source
fmt:
    cargo fmt

# Remove build artifacts
clean:
    cargo clean

# Install the binary, desktop entry, metainfo, and icon.
# For a user-local install (no sudo):
#   just rootdir="$HOME" prefix=.local install
install: build-release
    install -Dm0755 {{ bin-src }} {{ bin-dst }}
    install -Dm0644 data/{{ appid }}.desktop {{ desktop-dst }}
    install -Dm0644 data/{{ appid }}.metainfo.xml {{ metainfo-dst }}
    install -Dm0644 data/icons/scalable/apps/{{ appid }}.svg {{ icon-dst }}

# Remove installed files
uninstall:
    rm -f {{ bin-dst }} {{ desktop-dst }} {{ metainfo-dst }} {{ icon-dst }}

# Build a source tarball for distribution (secondary to Flatpak)
dist:
    #!/usr/bin/env bash
    set -eu
    mkdir -p target/dist/{{ name }}
    cp -r src data Cargo.toml Cargo.lock justfile README.md LICENSE target/dist/{{ name }}/
    tar -czf target/dist/{{ name }}-src.tar.gz -C target/dist {{ name }}
    rm -rf target/dist/{{ name }}
    echo "Created target/dist/{{ name }}-src.tar.gz"
