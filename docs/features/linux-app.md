# Linux app

TL;DR: build the AppImage on the Arch machine with `app/linux/build-appimage.sh`. Copy it to `~/Applications/Reeflect.AppImage` and start it once. After that, a user unit starts it at every login.

## Build on Arch

1. Install the build tools and libraries:

   ```bash
   sudo pacman -S --needed git base-devel rust nodejs npm webkit2gtk-4.1 \
     curl wget file openssl appmenu-gtk-module libappindicator-gtk3 librsvg fuse2
   ```

   - `webkit2gtk-4.1` draws the window; the other libraries are the Tauri list for Arch ([Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)).
   - `fuse2` runs AppImages: the bundler's own tools and the finished app.
   - `rust` must be 1.85 or newer (`rust-version` in `app/src-tauri/Cargo.toml`).
2. Get the code:

   ```bash
   git clone https://github.com/Plushly-Interactive/Reeflect.git ~/src/reeflect
   cd ~/src/reeflect && git checkout reeflect-sync
   ```

3. Build. The first build takes about 15 minutes; it prints `built <path>` at the end.

   ```bash
   app/linux/build-appimage.sh
   ```

4. Install the result:

   ```bash
   mkdir -p ~/Applications
   cp "$(ls -t app/src-tauri/target/release/bundle/appimage/*.AppImage | head -1)" ~/Applications/Reeflect.AppImage
   ```

5. Start it once: `~/Applications/Reeflect.AppImage &`. The first start writes `~/.config/systemd/user/reeflect.service` and enables it, so the next login starts Reeflect hidden in the tray.

The core library comes prebuilt from `app/native/x86_64-unknown-linux-gnu/`; the build does not compile reeflect-sync.

## Update

```bash
cd ~/src/reeflect && git pull
app/linux/build-appimage.sh
cp "$(ls -t app/src-tauri/target/release/bundle/appimage/*.AppImage | head -1)" ~/Applications/Reeflect.AppImage
systemctl --user restart reeflect
```

## What it reads

| Need | Source |
|---|---|
| Program in front | KDE: a KWin script; GNOME: the `reeflect-focus` extension (active from the next login); Hyprland, Sway, niri: their CLIs; other wlroots: foreign-toplevel; X11: EWMH; Steam Deck Game Mode: gamescope atoms |
| Last input | the compositor's idle notice (Wayland), `/dev/input` devices the user can read (controllers), Mutter on GNOME |
| Sound | `pw-dump` (PipeWire), `pactl` as fallback |
| Screen lock | logind `LockedHint` |

Data folder: `~/.local/share/app.reeflect`.

## Problems

- **Log**: `journalctl --user -u reeflect -f` shows the app's errors and its page console.
- **Build stops in linuxdeploy**: the script sets `NO_STRIP=true` already; run it from a terminal and read the last error line.
- **Window does not open** (`EGL_BAD_PARAMETER` in the log): the AppImage carries a `libwayland-*` copy. The script removes them; build again with the script, not with `npx tauri build` alone.
- **Idle never starts on X11**: X11 has no idle notice, so input comes only from `/dev/input`, and an unreadable device counts as always in use. Run `sudo usermod -aG input $USER`, then log in again.
