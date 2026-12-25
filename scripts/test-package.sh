#!/bin/sh
# Install the packed npm package in an empty folder, as a user would, and
# compress with its CLI, with require() and with import.
# Usage: sh scripts/test-package.sh <package.tgz>
set -e
root=$(cd "$(dirname "$0")/.." && pwd)
package=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
folder=$(mktemp -d)
cp "$package" "$folder/package.tgz"
cp "$root/examples/A17_FlightPlan-protected.pdf" "$folder/in.pdf"
cd "$folder"
echo '{ "private": true }' > package.json
npm install --no-audit --no-fund ./package.tgz

export COMPRESS_PDF_PASSWORD=a17
npx compress-pdf -f in.pdf -o cli.pdf --pages 1-2

check='analyze("cli.pdf", { pdfPassword: "a17" }).then(({ pages }) => {
  if (pages !== 2) throw new Error(`expected 2 pages, got ${pages}`);
})'
node -e "const { analyze } = require('compress-pdf'); $check"
node --input-type=module -e "import { analyze } from 'compress-pdf'; await $check"
echo "package: ok"
