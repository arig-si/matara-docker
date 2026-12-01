# This runs in the trusted donor. Both trees are on the daemon.
set -eu
set -o pipefail
donor=$1
cache=$2
layout=$3
published=$cache/$layout
staging=$cache/.staging

# An incomplete or mismatched release donor is infrastructure failure.
for executable in bin/matarunner bin/claude-agent-acp bin/codex-acp runtime/node; do
    test -f "$donor/$executable" && test -x "$donor/$executable" || exit 1
done

exec 9>"$cache/.lock"
flock -x 9
rm -rf -- "$staging"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

# Compare numeric ownership and modes for every entry (including symlinks).
# Separate the metadata from diff's recursive comparison of file bytes and link targets.
metadata() {
    find "$1" -printf '%P/%y/%m/%U/%G\0' | LC_ALL=C sort -z >"$2"
}
metadata "$donor" "$scratch/donor"
matches_donor() {
    metadata "$1" "$scratch/candidate" || exit 1
    cmp -s -- "$scratch/donor" "$scratch/candidate" || return "$?"
    diff -qr --no-dereference -- "$donor" "$1"
}

if [ -e "$published" ] || [ -L "$published" ]; then
    if [ ! -d "$published" ] || [ -L "$published" ]; then
        exit 65
    fi
    matches_donor "$published" || {
        [ "$?" -eq 1 ] && exit 65
        exit 1
    }
else
    [ "$4" = prepare ] || exit 65
    cp -a -- "$donor" "$staging"
    matches_donor "$staging" || exit 1
    mv -T -- "$staging" "$published"
fi
