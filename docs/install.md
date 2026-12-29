# Installing and packaging Amalgam Search

Amalgam Search uses standard Linux interfaces only: inotify, XDG directories, GTK 3,
X11 or Wayland, and D-Bus desktop protocols. It has no hard dependency on a particular
distribution, init system or package manager. A `.deb` package is provided for
Debian-based systems; every other distribution can use the portable archive or build
from source.

## Build from source (any distribution)

You need a current stable Rust toolchain ([rustup](https://rustup.rs)), a C compiler,
`pkg-config` and the GTK 3 development files:

| Distribution | Command |
|---|---|
| Debian, Ubuntu, Linux Mint, Pop!_OS | `sudo apt install build-essential pkg-config libgtk-3-dev` |
| Fedora | `sudo dnf install gcc pkg-config gtk3-devel` |
| Arch, Manjaro, EndeavourOS | `sudo pacman -S --needed base-devel gtk3` |
| openSUSE | `sudo zypper install gcc pkg-config gtk3-devel` |
| Alpine (musl) | `sudo apk add build-base pkgconf gtk+3.0-dev` |

```bash
cargo build --release --locked
# Command-line tool and index daemon only, without GTK:
cargo build --release --locked --no-default-features
```

The binary is `target/release/ams`.

### Install for your user only

```bash
install -Dm755 target/release/ams ~/.local/bin/ams
install -Dm644 packaging/amalgam-search.desktop ~/.local/share/applications/io.github.terminus_star.Amalgam.desktop
install -Dm644 packaging/amalgam-search.svg ~/.local/share/icons/hicolor/scalable/apps/amalgam-search.svg
for size in 16 22 24 32 48 64 128 256; do
  install -Dm644 packaging/icons/amalgam-search-$size.png ~/.local/share/icons/hicolor/${size}x${size}/apps/amalgam-search.png
done
```

Make sure `~/.local/bin` is on your `PATH`. Remove those files to uninstall. Your
settings (`~/.config/amalgam-search`) and index (`~/.cache/amalgam-search`) are kept until you
delete them.

## Debian, Ubuntu and Linux Mint package

```bash
cargo build --release --locked
python3 scripts/package.py --format deb
sudo apt install ./dist/amalgam-search_*_amd64.deb
```

For a package that also runs on older releases, build inside the provided Docker image
(Ubuntu 22.04 baseline: glibc 2.35, GTK 3.24). The result runs on Linux Mint 21+,
Ubuntu 22.04+, Debian 12+ and similar:

```bash
docker build --file packaging/Dockerfile --target export --output type=local,dest=dist/build .
python3 scripts/package.py --binary dist/build/ams
```

The script reads the binary's architecture and required glibc version, and writes the
package, a portable archive and `dist/manifest.json` with checksums. Pass
`--maintainer 'Name <email>'` for a public release. Installing or removing the package
never starts the application, enables autostart, or deletes user settings and indexes.
Remove it with `sudo apt remove amalgam-search`.

## Portable archive (other glibc distributions)

`scripts/package.py --format tar` produces `amalgam-search-<version>-linux-<arch>.tar.gz`
with the same `usr/` layout as the package. Run `usr/bin/ams` directly, or copy
the files as in "Install for your user only". The runtime needs GTK 3 (normally
installed with any desktop), a user D-Bus session for the tray and portals, and
`xdg-open`.

A glibc build does not run on musl-based systems such as Alpine; build from source
there.

## Snap

`snap/snapcraft.yaml` builds a strictly confined snap (core22 base, GNOME extension).
`.github/workflows/snap.yml` builds it in a clean LXD container, installs it and runs a
search with it; a published GitHub release also uploads it to the Snap Store when the
repository has a `SNAPCRAFT_STORE_CREDENTIALS` secret. To build it yourself, run
`snapcraft pack` (it needs snapd and LXD or Multipass).

A confined snap works differently from the package:

- It can index your **home folder**, except hidden files and folders directly inside it
  (`~/.config`, `~/.cache`…). Drives under `/media`, `/run/media` and `/mnt` need
  `snap connect amalgam-search:removable-media`. Recognising network folders and drives
  being plugged in needs `snap connect amalgam-search:mount-observe`. System folders such
  as `/usr` or `/etc` belong to the snap's own runtime, so indexing them is not useful.
- Open, Open With, Open Containing Folder and Move to Trash go through the desktop
  portal (`xdg-desktop-portal`). Open in Terminal and the file manager's custom actions
  are not offered, because a snap cannot start the computer's other programs. Properties
  shows Amalgam Search's own summary.
- **Start at login** works as usual; snapd starts the app with your session.
- Results in GNOME's overview and KRunner, and adding **Search Here** to file managers,
  are not available: a snap cannot install them.
- Thumbnails are made only for pictures, and kept in the snap's own cache.
- The index is kept in `~/snap/amalgam-search/common/.cache/amalgam-search` and the settings in
  `~/snap/amalgam-search/current/.config/amalgam-search`, separate from a package install.

## Starting automatically

Choose one of these, or neither:

- **Window in the tray at login.** Tick **Options → Interface → Start Amalgam Search at login**.
  This writes `~/.config/autostart/amalgam-search.desktop`, which starts `ams gui --hidden`;
  without a working tray the window stays visible. Untick it to remove the entry.
- **Background index service.** The package installs a systemd *user* unit but does not
  enable it. Enable it with `systemctl --user enable --now amalgam-search.service`; the window
  attaches to it when opened. Without systemd, start `ams daemon` with your
  session's autostart mechanism.

Enabling both is only useful if you want the index to keep running after the window
quits.

## Faster start-up checks (optional root helper)

The small root helper `ams-changes` lets the index ask btrfs which folders changed since it
last ran, and read NTFS volumes' file records directly, instead of walking every folder.
Without it everything still works, only the check after a restart is slower.

```sh
cargo build --release --bin ams-changes
sudo packaging/systemd/install-changes-helper.sh
```

The script installs the helper to `/usr/local/libexec`, its systemd socket and service, and adds
you to `/etc/amalgam-search/changes.conf`: your uid, your home folder if it is on btrfs, and each
NTFS volume you own and say yes to. Each user of the machine runs it once; it only adds lines, and
the helper answers each user only about folders that user owns. Run it again after editing the
file by hand, so the service may read the NTFS devices it lists.

## File manager integration

The package installs a **Search Here with Amalgam Search** entry for folders in Nemo
(`/usr/share/nemo/actions`) and Dolphin (`/usr/share/kio/servicemenus`). GNOME Files
(Nautilus), Caja and Thunar keep such entries per user: add it for your account in
**Options → Interface**, which also covers Nemo and Dolphin for a portable or per-user
install. It writes a script to `~/.local/share/nautilus/scripts` or
`~/.config/caja/scripts`, a custom action to `~/.config/Thunar/uca.xml` (keeping your
other actions), or an action or service menu under `~/.local/share`, and removes it again
from the same place.

## Desktop search (GNOME Shell, KRunner)

The package installs a GNOME Shell search provider
(`/usr/share/gnome-shell/search-providers/io.github.terminus_star.Amalgam.search-provider.ini`),
a KRunner plugin (`/usr/share/krunner/dbusplugins/amalgam-search.desktop`) and the D-Bus
service that starts `ams search-provider` when the desktop searches
(`/usr/share/dbus-1/services/io.github.terminus_star.Amalgam.SearchProvider.service`). Nothing
runs until you search, and the provider exits a minute after the last search. Turn the
results off in GNOME Settings → Search or in KDE's KRunner settings.

GNOME Shell reads search providers only from the system data folders, so a per-user
install cannot offer them there. KRunner and D-Bus also read per-user folders: copy
`packaging/amalgam-search-krunner.desktop` to `~/.local/share/krunner/dbusplugins/` and
`packaging/io.github.terminus_star.Amalgam.SearchProvider.service` to
`~/.local/share/dbus-1/services/`, changing its `Exec=` line to where `ams` is.

## Desktop compatibility

- **Global shortcut.** On X11 Amalgam Search registers the shortcut directly. On Wayland it uses
  the GlobalShortcuts portal where the compositor provides one; the desktop may ask
  you to confirm. You can also bind `ams toggle` to a key in your desktop's
  keyboard settings.
- **Tray icon.** Uses StatusNotifierItem, as on Cinnamon, KDE Plasma, Xfce (with its status
  notifier plugin), MATE and Budgie. GNOME needs the AppIndicator extension. Without a tray,
  the window stays available and closing it quits.
- **Wayland window behaviour.** Showing and hiding the window from the shortcut is fully
  verified on X11. On Wayland the compositor decides about focus, and behaviour can vary.
