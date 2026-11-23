# README, Prerequisites, Linux (Debian/Ubuntu): Git, a C toolchain, curl; and the GUI crates'
# system packages. As root (the README's `sudo`).
export DEBIAN_FRONTEND=noninteractive
sudo apt-get update
sudo apt-get install -y git build-essential pkg-config curl
sudo apt-get install -y libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-dev libx11-xcb-dev libxcb1-dev libvulkan-dev libvulkan1
