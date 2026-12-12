#!/usr/bin/env bash
# The third-party programs a cfrg release carries, cross-built with the Go toolchain: the Forgejo runner for macOS and FreeBSD and
# git-lfs for macOS. Upstream publishes the runner for Linux only and Apple's git has no `git lfs`, so a build clone for those systems
# cannot fetch them; every file is a static executable (CGO_ENABLED=0, no cgo dependency) for x86_64.
#
# Usage: release-cross.sh <output directory>   (called by .forgejo/workflows/release.yml with `go` on the PATH)
#
# Each program is built from the module at one pinned upstream version, fetched through the Go module proxy and checked against the Go
# checksum database. The files are named <program>-v<version>-<target triple> (the asset form of the release), where <version> is the
# UPSTREAM version, not cfrg's. To ship a new upstream version: change the pin below, bump the version of the cfrg release (a new
# release is the only way to publish another file), and run the release.
#
# Licences: the Forgejo runner is GPL-3.0-or-later (source: the module below at that tag), git-lfs is MIT (source: the module below at
# that tag); both are built unmodified.
set -euo pipefail

out=${1:?usage: release-cross.sh <output directory>}
mkdir -p "$out"
out=$(cd "$out" && pwd)

# The pins. The runner version must equal the one the dispatcher registers with.
RUNNER_MODULE=code.forgejo.org/forgejo/runner/v13
RUNNER_VERSION=13.1.0
LFS_MODULE=github.com/git-lfs/git-lfs/v3
LFS_VERSION=3.8.1

work=$(mktemp -d)
trap 'chmod -R u+w "$work" 2>/dev/null; rm -rf "$work"' EXIT
export GOPATH="$work/gopath" GOCACHE="$work/gocache" CGO_ENABLED=0 GOFLAGS=-trimpath GOTOOLCHAIN=${GOTOOLCHAIN:-auto}
unset GOBIN GOOS GOARCH

# build <module> <version> <goos> <goarch> <ldflags> <built binary name> <release name> <target triple> <file kind pattern>
build() {
  local module=$1 version=$2 goos=$3 goarch=$4 ldflags=$5 bin=$6 name=$7 triple=$8 kind=$9
  GOOS=$goos GOARCH=$goarch go install -ldflags "$ldflags" "$module@v$version"
  local built="$GOPATH/bin/${goos}_${goarch}/$bin" dest="$out/$name-v$version-$triple"
  test -f "$built" || { echo "$name: no binary at $built" >&2; exit 1; }
  install -m 0755 "$built" "$dest"
  # The file must be the right kind of executable, must name its version, and must leave no build path behind.
  file -b "$dest" | grep -q -E "$kind" || { echo "$name is not $kind: $(file -b "$dest")" >&2; exit 1; }
  grep -a -q -F "$version" "$dest" || { echo "$name does not carry its version $version" >&2; exit 1; }
  if grep -a -q -F -e "$work" -e "${HOME:-/nonexistent}/" "$dest"; then echo "a build path is left in $name" >&2; exit 1; fi
  echo "built $(basename "$dest") ($(stat -c %s "$dest") bytes)"
}

# Same flags as the Nix recipes these replace: stripped, no build id, the version the program reports set at link time.
runner_ldflags="-s -w -X ${RUNNER_MODULE}/internal/pkg/ver.version=v${RUNNER_VERSION} -buildid="
lfs_ldflags="-s -w -X ${LFS_MODULE}/config.Vendor=${LFS_VERSION} -buildid="

build "$RUNNER_MODULE" "$RUNNER_VERSION" darwin amd64 "$runner_ldflags" runner forgejo-runner x86_64-apple-darwin 'Mach-O 64-bit x86_64 executable'
build "$RUNNER_MODULE" "$RUNNER_VERSION" freebsd amd64 "$runner_ldflags" runner forgejo-runner x86_64-unknown-freebsd 'ELF 64-bit LSB executable, x86-64.*FreeBSD'
build "$LFS_MODULE" "$LFS_VERSION" darwin amd64 "$lfs_ldflags" git-lfs git-lfs x86_64-apple-darwin 'Mach-O 64-bit x86_64 executable'
