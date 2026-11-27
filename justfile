name := 'cosmic-ext-net-info'
export APPID := 'io.github.AnyookDev.cosmic-ext-net-info'

# Local user installation paths (no sudo needed)
home := env_var('HOME')
rootdir := home / '.local'
bindir := 'bin'
sharedir := 'share'
iconsdir := sharedir / 'icons/hicolor'
appdir := sharedir / 'applications'
metainfodir := sharedir / 'metainfo'

base-dir := absolute_path(rootdir)
targetdir := 'target'
bin-src := targetdir / 'release' / name
bin-dst := base-dir / bindir / name

# Build the applet
build:
    cargo build --release

# Build and install locally to ~/.local
install: build
    #!/usr/bin/env bash
    set -ex
    
    # Create directories
    mkdir -p {{base-dir}}/{{bindir}}
    mkdir -p {{base-dir}}/{{appdir}}
    mkdir -p {{base-dir}}/{{iconsdir}}/scalable/apps
    mkdir -p {{base-dir}}/{{metainfodir}}
    
    # Install binary
    cp {{bin-src}} {{bin-dst}}
    chmod +x {{bin-dst}}
    
    # Install desktop file
    cp data/{{APPID}}.desktop {{base-dir}}/{{appdir}}/
    
    # Install icon
    cp data/icons/scalable/apps/{{APPID}}.svg {{base-dir}}/{{iconsdir}}/scalable/apps/
    
    # Install metainfo (if it exists)
    if [ -f data/{{APPID}}.metainfo.xml ]; then
        cp data/{{APPID}}.metainfo.xml {{base-dir}}/{{metainfodir}}/
    fi
    
    echo "✓ Installed {{name}} to {{base-dir}}"
    echo "  Binary: {{bin-dst}}"
    echo "  Desktop: {{base-dir}}/{{appdir}}/{{APPID}}.desktop"
    echo "  Icon: {{base-dir}}/{{iconsdir}}/scalable/apps/{{APPID}}.svg"
    echo "  Metainfo: {{base-dir}}/{{metainfodir}}/{{APPID}}.metainfo.xml (if present)"
    echo ""
    echo "Make sure {{base-dir}}/{{bindir}} is in your PATH:"
    echo '  export PATH="$HOME/.local/bin:$PATH"'
    echo ""
    echo "Log out and back in for COSMIC to detect the applet."

# Install to system (requires sudo)
install-system: build
    #!/usr/bin/env bash
    set -ex
    
    sudo mkdir -p /usr/{{bindir}}
    sudo mkdir -p /usr/{{appdir}}
    sudo mkdir -p /usr/{{iconsdir}}/scalable/apps
    sudo mkdir -p /usr/{{metainfodir}}
    
    sudo cp {{bin-src}} /usr/{{bindir}}/
    sudo chmod +x /usr/{{bindir}}/{{name}}
    
    sudo cp data/{{APPID}}.desktop /usr/{{appdir}}/
    sudo cp data/icons/scalable/apps/{{APPID}}.svg /usr/{{iconsdir}}/scalable/apps/
    
    if [ -f data/{{APPID}}.metainfo.xml ]; then
        sudo cp data/{{APPID}}.metainfo.xml /usr/{{metainfodir}}/
    fi
    
    echo "✓ Installed system-wide to /usr"
    echo "Log out and back in for COSMIC to detect the applet."

# Uninstall from ~/.local
uninstall:
    rm -f {{bin-dst}}
    rm -f {{base-dir}}/{{appdir}}/{{APPID}}.desktop
    rm -f {{base-dir}}/{{iconsdir}}/scalable/apps/{{APPID}}.svg
    rm -f {{base-dir}}/{{metainfodir}}/{{APPID}}.metainfo.xml
    echo "✓ Uninstalled from {{base-dir}}"

# Uninstall system install
uninstall-system:
    sudo rm -f /usr/{{bindir}}/{{name}}
    sudo rm -f /usr/{{appdir}}/{{APPID}}.desktop
    sudo rm -f /usr/{{iconsdir}}/scalable/apps/{{APPID}}.svg
    sudo rm -f /usr/{{metainfodir}}/{{APPID}}.metainfo.xml
    echo "✓ Uninstalled from /usr"

# Clean build artifacts
clean:
    cargo clean

# Run with logging for debugging
run:
    RUST_LOG=cosmic_ext_net_info=info,libcosmic=warn,cosmic::applet=debug cargo run

# Run the installed version
run-installed:
    {{bin-dst}}

# Format code
fmt:
    cargo fmt

# Check code
check:
    cargo check
    cargo clippy --all-features

# Verify installation exists
verify:
    #!/usr/bin/env bash
    echo "Checking installation..."
    test -f {{bin-dst}} && echo "✓ Binary: {{bin-dst}}" || echo "✗ Binary missing"
    test -f {{base-dir}}/{{appdir}}/{{APPID}}.desktop && echo "✓ Desktop file" || echo "✗ Desktop file missing"
    test -f {{base-dir}}/{{iconsdir}}/scalable/apps/{{APPID}}.svg && echo "✓ Icon" || echo "✗ Icon missing"
    test -f {{base-dir}}/{{metainfodir}}/{{APPID}}.metainfo.xml && echo "✓ Metainfo" || echo "✗ Metainfo missing"
    echo ""
    echo "PATH check:"
    echo $PATH | grep -q "{{rootdir}}/{{bindir}}" && echo "✓ ~/.local/bin in PATH" || echo "⚠ ~/.local/bin NOT in PATH"

# Build for distribution (creates tarball)
dist: build
    #!/usr/bin/env bash
    mkdir -p target/dist/{{name}}
    cp {{bin-src}} target/dist/{{name}}/
    cp -r data target/dist/{{name}}/
    cp justfile target/dist/{{name}}/
    cp Cargo.toml target/dist/{{name}}/
    tar -czf target/dist/{{name}}.tar.gz -C target/dist {{name}}
    echo "✓ Created target/dist/{{name}}.tar.gz"
