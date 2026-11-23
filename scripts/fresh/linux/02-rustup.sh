# README, Prerequisites, Linux: rustup (rustup.rs), as the user. rustup-init is pinned by
# version and SHA-256 (as on Windows), and runs with -y: the default installation the README's
# command gives. The pinned toolchain of rust-toolchain.toml installs itself on the first cargo
# command in the repository; the next steps run in a new login shell, as after "open a new
# terminal".
set -eu
dl=$(mktemp -d)
echo 'rustup-init @RUSTUP_VERSION@'
curl --proto '=https' --tlsv1.2 -sSfL -o "$dl/rustup-init" '@RUSTUP_URL@'
echo '@RUSTUP_SHA@  '"$dl/rustup-init" | sha256sum -c -
chmod +x "$dl/rustup-init"
"$dl/rustup-init" -y
rm -rf "$dl"
