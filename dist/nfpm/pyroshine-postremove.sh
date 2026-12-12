#!/bin/sh
# Post-remove script for Pyroshine packages.

udevadm control --reload || true

# Unload the AppArmor profile when the package and its profile are gone.
if [ ! -f /etc/apparmor.d/pyroshine ] && [ -w /sys/kernel/security/apparmor/.remove ]; then
  printf pyroshine > /sys/kernel/security/apparmor/.remove 2>/dev/null || true
fi
gtk-update-icon-cache -q -t /usr/share/icons/hicolor 2>/dev/null || true
update-desktop-database -q /usr/share/applications 2>/dev/null || true
