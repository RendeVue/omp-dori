#!/bin/sh
# Holds the number of packages each Cataly build depends on to the counts in
# scripts/dependency-ceilings (DESIGN 10.2: few, well-known crates). CI's `cargo deny` job runs it:
#
#   sh scripts/dependency-count.sh [ceilings-file]
#
# For the default build and the voice release build (`--features voice`) on each release target,
# it counts the distinct packages (name and version, so two versions of one crate count twice) of
# the normal-dependency graph, proc macros included: no build-only or dev-only crates. Each
# target's graph is read by name, whatever the host is, so any machine counts what CI counts. A
# count must equal its line exactly: one above means a new dependency, one below a ceiling left
# too high for the next pull request to fill unnoticed. A missing line or a cargo failure fails
# too.
#
# Needs cargo and awk; reads only the locked graph (`cargo tree --locked`).
set -eu
export LC_ALL=C

root="$(cd "$(dirname "$0")/.." && pwd)"
ceilings="${1:-$root/scripts/dependency-ceilings}"
[ -r "$ceilings" ] || {
	echo "dependency-count: cannot read $ceilings" >&2
	exit 1
}
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

failed=
error() {
	echo "::error::dependency-count: $*" >&2
	failed=1
}

# check <build> <target> <triple> [cargo feature flags...]
check() {
	build=$1 target=$2 triple=$3
	shift 3
	max=$(awk -v k="$build $target" '$1 " " $2 == k { print $3; exit }' "$ceilings")
	case $max in
	'' | *[!0-9]*)
		error "$ceilings has no count for the $build build on $target"
		return 0
		;;
	esac
	if ! cargo tree --locked --quiet --manifest-path "$root/Cargo.toml" --target "$triple" \
		-e normal --prefix none "$@" >"$tmp"; then
		error "cargo tree failed for the $build build on $target"
		return 0
	fi
	n=$(sed -e 's/ (\*)$//' -e 's/ (proc-macro)//' "$tmp" | grep -v '^$' | sort -u | wc -l | tr -d ' ')
	if [ "$n" -eq "$max" ]; then
		echo "dependency-count: the $build build on $target depends on $n packages"
	elif [ "$n" -gt "$max" ]; then
		error "the $build build on $target depends on $n packages, $((n - max)) more than its $max. A pull request that adds a dependency sets \"$build $target $n\" in $ceilings and says why the crate is worth it (DESIGN.md 10.2)."
	else
		error "the $build build on $target depends on $n packages, $((max - n)) fewer than its $max: set \"$build $target $n\" in $ceilings, so the room is not filled unnoticed later."
	fi
}

for t in linux-x64:x86_64-unknown-linux-gnu linux-arm64:aarch64-unknown-linux-gnu \
	darwin-arm64:aarch64-apple-darwin darwin-x64:x86_64-apple-darwin; do
	check default "${t%%:*}" "${t#*:}"
	check voice "${t%%:*}" "${t#*:}" --features voice
done
[ -z "$failed" ]
