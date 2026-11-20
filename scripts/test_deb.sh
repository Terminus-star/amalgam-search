#!/usr/bin/env bash
# Runs inside an ephemeral distro container, never on the user's host.
set -euo pipefail
if [[ ! -f /.dockerenv || "${AMS_PACKAGE_TEST:-}" != 1 ]]; then
  echo 'Refusing host installation: use a disposable test container.' >&2
  exit 2
fi
base_package=$1
upgrade_package=$2
export DEBIAN_FRONTEND=noninteractive
# Minimal Ubuntu containers strip /usr/share/doc by policy. Restore normal
# desktop installation behavior so the package's included notices are checked.
for dpkg_policy in /etc/dpkg/dpkg.cfg.d/*; do
  sed -i '\@path-exclude=/usr/share/doc/@d' "$dpkg_policy"
done
apt-get update
apt-get install -y --no-install-recommends "$base_package"
test "$(stat -c '%a' /usr/bin/ams)" = 755
test -f /usr/share/applications/io.github.terminus_star.Amalgam.desktop
test -f /usr/share/icons/hicolor/scalable/apps/amalgam-search.svg
test -f /usr/share/nemo/actions/amalgam-search-here.nemo_action
test -f /usr/share/kio/servicemenus/amalgam-search-here.desktop
test -f /usr/share/doc/amalgam-search/licenses/dependencies.json
test ! -e /etc/systemd/user/default.target.wants/amalgam-search.service
test ! -e /root/.config/autostart/amalgam-search.desktop
mkdir -p /tmp/ams-files
printf 'fixture\n' > /tmp/ams-files/invoice.pdf
ams --data-dir /tmp/ams-cache index --root /tmp/ams-files
test "$(ams --data-dir /tmp/ams-cache search ext:pdf)" = /tmp/ams-files/invoice.pdf
settings_before=$(sha256sum /tmp/ams-cache/settings.json)
dpkg -i "$upgrade_package"
test "$(sha256sum /tmp/ams-cache/settings.json)" = "$settings_before"
# Desktop search: GNOME Shell provider, KRunner plugin, D-Bus activation.
test -f /usr/share/gnome-shell/search-providers/io.github.terminus_star.Amalgam.search-provider.ini
test -f /usr/share/krunner/dbusplugins/amalgam-search.desktop
grep -q '^Exec=/usr/bin/ams search-provider$' /usr/share/dbus-1/services/io.github.terminus_star.Amalgam.SearchProvider.service
test "$(ams --data-dir /tmp/ams-cache search ext:pdf)" = /tmp/ams-files/invoice.pdf

# The GUI's native libraries must be covered by the application package. These
# additional packages are the isolated test infrastructure and software renderer.
apt-get install -y --no-install-recommends xvfb xdotool xclip imagemagick dbus-x11 python3 python3-dbus python3-gi gir1.2-glib-2.0 gir1.2-gtk-3.0 python3-xlib libgl1-mesa-dri
python3 /tests/test_ui.py --binary /usr/bin/ams --tray --output /tmp/ams-ui-proof
cat /tmp/ams-ui-proof/result.json
python3 /tests/test_search_provider.py --binary /usr/bin/ams
dpkg --remove amalgam-search
test ! -e /usr/bin/ams
test ! -e /usr/share/applications/io.github.terminus_star.Amalgam.desktop
test "$(sha256sum /tmp/ams-cache/settings.json)" = "$settings_before"
test -f /tmp/ams-cache/index.bin
printf 'AMS_DEB_QA_PASS: install, upgrade, native UI, desktop search, remove, user data preserved\n'
