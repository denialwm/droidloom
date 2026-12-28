#!/bin/sh
# Install or update Droidloom on Arch Linux (x86_64), Arch Linux ARM (aarch64),
# Ubuntu, Debian, openSUSE and Fedora (x86_64), Bazzite and other
# image-based Fedoras included.
set -eu

packages='droidloom-runtime droidloom-image'
case "${1:-}" in
  --help|-h)
    printf 'Usage: sh install.sh [--gapps | --microg]\nAdds the Droidloom package repository and installs/updates Droidloom.\n--gapps also installs Google apps (Play Store and Play services).\n--microg also installs microG (open-source Services and Companion).\n'
    exit 0 ;;
  --gapps) packages="$packages droidloom-gapps" ;;
  --microg) packages="$packages droidloom-microg" ;;
  '') ;;
  *) printf 'Unknown argument: %s\n' "$1" >&2; exit 1 ;;
esac
[ "$#" -le 1 ] || exit 1
machine=$(uname -m)
case "$machine" in
  x86_64|aarch64) ;;
  *) echo 'Droidloom packages require x86_64 or aarch64.' >&2; exit 1 ;;
esac
# Keep privileges in this small, reviewable installer. The package manager owns installation,
# dependencies, updates and lifecycle hooks; no runtime setup is performed here.
as_root() {
  if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi
}

repository=$(mktemp)
trap 'rm -f "$repository" "$repository.key" "$repository.unsigned"' EXIT HUP INT TERM
releases=https://github.com/denialwm/droidloom/releases/download/packages

pacman_install() {
config=/etc/pacman.conf
include=/etc/pacman.d/droidloom.conf
cat > "$repository" <<REPO
[droidloom]
SigLevel = Required
Server = https://denialwm.github.io/droidloom/$machine
CacheServer = $releases
REPO
# What this installer wrote before the repository was signed: replaced.
cat > "$repository.unsigned" <<REPO
[droidloom]
# Droidloom currently publishes unsigned packages over HTTPS.
SigLevel = Never
Server = https://denialwm.github.io/droidloom/$machine
CacheServer = $releases
REPO

# Refuse conflicting manual configurations instead of creating duplicate repos.
if pacman-conf --repo-list | grep -qx droidloom; then
  if ! [ -f "$include" ] || ! grep -qxF "Include = $include" "$config" ||
     { [ "$(cat "$repository")" != "$(cat "$include")" ] &&
       [ "$(cat "$repository.unsigned")" != "$(cat "$include")" ]; }; then
    echo 'An existing Droidloom repository differs. Review /etc/pacman.conf and /etc/pacman.d/droidloom.conf first.' >&2
    exit 1
  fi
fi
printf '%s\n' 'This adds the signed Droidloom repository and the key that signs it to pacman.' \
  'Administrator access is needed to write pacman configuration and install packages.' \
  'Pacman will ask before a full system upgrade and installation of Droidloom.'
key_file
as_root pacman-key --add "$repository.key"
as_root pacman-key --lsign-key "$fingerprint"
as_root install -m 644 "$repository" "$include"
if ! grep -qxF "Include = $include" "$config"; then
  as_root cp -p "$config" "$config.droidloom.bak"
  printf '\nInclude = %s\n' "$include" | as_root tee -a "$config" >/dev/null
fi
# Full upgrade avoids Arch partial upgrades; keep pacman's confirmation prompt.
# shellcheck disable=SC2086 # package names, split on purpose
as_root pacman -Syu --needed $packages
}

# The key that signs the pacman, APT and DNF repositories.
fingerprint=AE4108FA5E91E26BE0EE331E0F5B3AD16E023091
key_file() {
  cat > "$repository.key" <<'KEY'
-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEamT4UxYJKwYBBAHaRw8BAQdAHCgDMjTKWvlTgtI0C0YWWcEqbXzmlEFi0+fk
vzsxg1a0QURvY3RvciBMb2dpeCAoRGVuaWFsIFJlcG9zaXRvcnkgU2lnbmluZykg
PGRvY3Rvci5sb2dpeEBnbWFpbC5jb20+iJYEExYKAD4WIQSuQQj6XpHia+DuMx4P
WzrRbgIwkQUCamT4UwIbAQUJCWYBgAULCQgHAgYVCgkICwIEFgIDAQIeAQIXgAAK
CRAPWzrRbgIwkREzAQD/cXGPfwLvWsixzYDHJsCBEV0FcZ5vuR4dSXFcYzpRNQD9
FqZGLCAKKsI6uFMG7WTschlsFO+LMsN2RIAFl2TTZwC4MwRqZPhTFgkrBgEEAdpH
DwEBB0CFzTLBDzyZXdBfJSTKwiHBuU0erN5h+BJiiyTEWAWkaIj1BBgWCgAmFiEE
rkEI+l6R4mvg7jMeD1s60W4CMJEFAmpk+FMCGwIFCQHhM4AAgQkQD1s60W4CMJF2
IAQZFgoAHRYhBAsFZbAkDYPGu+VYI2viHKrN0My3BQJqZPhTAAoJEGviHKrN0My3
Ct0BAPHSeHV1ONmzO3nJTzVw9f0o7XHNmp7ZUeTEbegwRcngAQDIICiDV+MLXwJo
HEVYwuw079te7rwAzEPYzASDflXKCyUQAP9tTrtAGhND/jl4YOjNx2wGzIj2J9C4
PO4RsuVQrxy+hwD8Duuz1jmsxl9P3UiX4RoleJHcjQi+2iszd/Sog1pslwU=
=gCe+
-----END PGP PUBLIC KEY BLOCK-----
KEY
}
write_key() {
  key_file
  as_root install -D -m 644 "$repository.key" "$1"
}

other_install() {
  printf '%s\n' "This adds the signed Droidloom repository on GitHub." \
    'Administrator access is needed to write the repository configuration and install packages.'
}

apt_install() {
  cat > "$repository" <<REPO
Types: deb
URIs: $releases
Suites: ./
Architectures: amd64
Signed-By: /etc/apt/keyrings/droidloom.asc
REPO
  other_install
  write_key /etc/apt/keyrings/droidloom.asc
  as_root install -m 644 "$repository" /etc/apt/sources.list.d/droidloom.sources
  as_root apt-get update
  # shellcheck disable=SC2086 # package names, split on purpose
  as_root apt-get install $packages
}

dnf_install() {
  # The signed index carries each package's checksum.
  cat > "$repository" <<REPO
[droidloom]
name=Droidloom
baseurl=https://denialwm.github.io/droidloom/rpm/\$basearch
enabled=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
REPO
  other_install
  write_key /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
  as_root install -m 644 "$repository" /etc/yum.repos.d/droidloom.repo
  if [ -e /run/ostree-booted ]; then
    # shellcheck disable=SC2086 # package names, split on purpose
    as_root rpm-ostree install --idempotent $packages
    next='Restart the computer, then run'
  else
    # shellcheck disable=SC2086 # package names, split on purpose
    as_root dnf install --refresh $packages
  fi
}

zypper_install() {
  # The signed index carries each package's checksum. zypper finds the packages
  # through the mirror list.
  cat > "$repository" <<REPO
[droidloom]
name=Droidloom
mirrorlist=https://denialwm.github.io/droidloom/rpm/x86_64/mirrorlist
enabled=1
autorefresh=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
REPO
  other_install
  write_key /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
  as_root rpm --import /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
  as_root install -m 644 "$repository" /etc/zypp/repos.d/droidloom.repo
  as_root zypper refresh droidloom
  # shellcheck disable=SC2086 # package names, split on purpose
  as_root zypper install $packages
}

next=Run
if command -v pacman >/dev/null; then
  pacman_install
elif [ -e /etc/NIXOS ]; then
  echo 'On NixOS, Droidloom is a flake: https://github.com/denialwm/droidloom/blob/main/docs/INSTALL.md' >&2
  exit 1
elif [ "$machine" != x86_64 ]; then
  echo 'On aarch64, Droidloom packages are for Arch Linux ARM only.' >&2
  exit 1
elif command -v apt-get >/dev/null; then
  apt_install
elif grep -qs '^ID_LIKE=.*suse' /etc/os-release; then
  zypper_install
elif command -v dnf >/dev/null; then
  dnf_install
else
  echo 'Droidloom has packages for Arch Linux, Ubuntu, Debian, Fedora, openSUSE and NixOS.' >&2
  exit 1
fi
printf '\nDroidloom is installed. %s droidloomctl start as your ordinary desktop user.\n' "$next"
