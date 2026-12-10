#!/usr/bin/env bash
# Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
# Stage the Lantern PDF Nightly-only handoff for the Arch packager.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
source_tree="$1"
work="$2"
destination="$3"
basename="$4"
stage="$work/$basename"

mkdir -p "$work"
cp -R "$source_tree" "$stage"
mkdir "$stage/bin/.lantern-pdf-nightly"
mv "$stage/bin/lantern-pdf" "$stage/bin/.lantern-pdf-nightly/lantern-pdf"
cp "$here/nightly-arch-launch.sh" "$stage/bin/lantern-pdf"
chmod 755 "$stage/bin/lantern-pdf"
# Keep OCR models under share/lantern-pdf-nightly so the Arch nightly package can install
# side-by-side with stable io.github.bluetwinklez.lantern-pdf without file conflicts on /usr/share/lantern-pdf.
if [[ -d "$stage/share/lantern-pdf" ]]; then
  mv "$stage/share/lantern-pdf" "$stage/share/lantern-pdf-nightly"
fi
tar -C "$work" -czf "$destination/$basename.tar.gz" "$basename"
echo "wrote $destination/$basename.tar.gz"
