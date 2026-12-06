# Dev image for TurtleGIT: toolchain + Slint/X11/Wayland/GL libs. Nothing is installed on the host.
FROM debian:13
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl build-essential pkg-config git \
      libgtk-4-dev libadwaita-1-dev \
      libx11-dev libxcursor-dev libxrandr-dev libxi-dev libxkbcommon-dev libxkbcommon-x11-dev \
      libwayland-dev libgl1-mesa-dev libegl1-mesa-dev libfontconfig1-dev libfreetype-dev \
      xvfb xauth x11-utils imagemagick xdotool fonts-dejavu-core mesa-utils libgl1-mesa-dri \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -c clippy -c rustfmt --default-toolchain stable \
    && rustc --version
# Tools to try the app's integrations in `./dev.sh run` (windows open on the forwarded X11
# display): a terminal for the command line, `ping` as a long-running command, and a small
# GUI text editor for F4, and a MIME database + icon theme for file-type icons (the
# desktop's own are mounted in by `dev.sh run`). Separate layer = cheap rebuild.
RUN apt-get update && apt-get install -y --no-install-recommends xterm iputils-ping mousepad shared-mime-info adwaita-icon-theme \
    && rm -rf /var/lib/apt/lists/*
# xclip: test tool only (clipboard integration test in the core crate; the app does not use it).
RUN apt-get update && apt-get install -y --no-install-recommends xclip \
    && rm -rf /var/lib/apt/lists/*
# rpmbuild: `./dev.sh package` builds the .rpm from packaging/turtlegit.spec (separate layer).
RUN apt-get update && apt-get install -y --no-install-recommends rpm file \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /work
# 7-Zip: lets the archive tests exercise the external-tool paths (`7zz`/`7z`); the app only uses it when present.
RUN apt-get update && apt-get install -y --no-install-recommends 7zip \
    && rm -rf /var/lib/apt/lists/*
# OpenSSH client + server: the SFTP tests start a private unprivileged sshd (skipped when missing).
RUN apt-get update && apt-get install -y --no-install-recommends openssh-client openssh-server libnss-wrapper \
    && rm -rf /var/lib/apt/lists/*
