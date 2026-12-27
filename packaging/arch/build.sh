#!/usr/bin/env bash
# Build the Arch package and its pacman repo database from the committed HEAD.
# Run as a normal user; installs nothing.
#
# Usage: packaging/arch/build.sh [output-dir]
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
out="$(realpath -m "${1:-$root/dist-arch}")"
version="$(grep -m1 '"version"' "$root/package.json" | sed 's/.*: *"\(.*\)".*/\1/')"

work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
sed "s/^pkgver=.*/pkgver=$version/" "$here/PKGBUILD" > "$work/PKGBUILD"
git -C "$root" archive --prefix="chrona-$version/" -o "$work/chrona-$version.tar.gz" HEAD

# everything is assembled here, so nothing stale can end up in the database
repo="$work/repo"
mkdir "$repo"
(cd "$work" && PKGDEST="$repo" SRCDEST="$work" BUILDDIR="$work/build" makepkg --force --noconfirm)

cd "$repo"
repo-add chrona.db.tar.gz ./*.pkg.tar.zst
# repo-add leaves chrona.db and chrona.files as symlinks; a release asset has
# to be a real file.
for f in db files; do
  mv -fT "chrona.$f.tar.gz" "chrona.$f"
done

mkdir -p "$out"
cp -f ./*.pkg.tar.zst chrona.db chrona.files "$out/"
