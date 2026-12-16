# Stock Ubuntu 26.04 GNOME session pieces, run headless for recording,
# with the desktop portal for the clipboard, a text editor and LibreOffice
# Writer to paste into and Korean for the Korean take.
FROM ubuntu:26.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      gnome-shell ubuntu-session ubuntu-settings gnome-settings-daemon \
      gnome-shell-extension-ubuntu-dock gnome-shell-extension-appindicator \
      yaru-theme-gnome-shell yaru-theme-gtk yaru-theme-icon yaru-theme-sound fonts-ubuntu \
      ubuntu-wallpapers ubuntu-wallpapers-resolute xwayland \
      pipewire pipewire-bin wireplumber gstreamer1.0-pipewire gstreamer1.0-tools \
      gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
      libgl1-mesa-dri libegl1 libgles2 mesa-vulkan-drivers \
      dbus dbus-user-session dbus-x11 python3 python3-dbus python3-gi gir1.2-glib-2.0 \
      ffmpeg python3-pil fonts-dejavu-core libxkbcommon0 libwayland-client0 libwayland-egl1 \
      libxcursor1 libxrandr2 libxi6 libx11-xcb1 libxkbcommon-x11-0 gir1.2-dbusmenu-glib-0.4 at-spi2-core procps iproute2 \
      gnome-control-center-data gsettings-desktop-schemas \
      xdg-desktop-portal xdg-desktop-portal-gnome gnome-text-editor \
      libreoffice-writer libreoffice-gtk3 libreoffice-style-yaru libreoffice-l10n-ko \
      locales language-pack-ko language-pack-gnome-ko fonts-noto-cjk \
 && locale-gen en_US.UTF-8 ko_KR.UTF-8 \
 && rm -rf /var/lib/apt/lists/*
RUN id ubuntu >/dev/null 2>&1 && (usermod -l user -d /home/user -m ubuntu && groupmod -n user ubuntu) || useradd -m -u 1000 -s /bin/bash user
