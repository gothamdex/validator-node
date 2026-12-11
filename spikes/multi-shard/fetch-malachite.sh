#!/bin/sh
# Fetch Malachite at the commit this spike was written against and apply the
# one change the spike needs (see malachite-test-app.patch).
set -eu

REV=0a7347f3a73202336459626563dfef1bdf9546d1
HERE=$(cd "$(dirname "$0")" && pwd)

if [ -d "$HERE/malachite" ]; then
    echo "malachite/ already exists; remove it to fetch again" >&2
    exit 1
fi

git clone https://github.com/circlefin/malachite "$HERE/malachite"
git -C "$HERE/malachite" checkout --quiet "$REV"
git -C "$HERE/malachite" apply "$HERE/malachite-test-app.patch"
echo "malachite at $REV, patched"
