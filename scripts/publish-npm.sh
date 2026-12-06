#!/usr/bin/env bash
set -euo pipefail

if [[ -z "${NPM_TOKEN:-}" ]]; then
  echo "Error: NPM_TOKEN environment variable not set"
  echo "Create a token at https://www.npmjs.com/settings/tokens and export NPM_TOKEN=your_token"
  exit 1
fi

echo "//registry.npmjs.org/:_authToken=${NPM_TOKEN}" > ~/.npmrc
chmod 600 ~/.npmrc

echo "Building and publishing npm packages..."

cd /Users/adm/Documents/Repos/oxide

# Build all packages first
echo "Building packages..."
pnpm --filter="./packages/*" run build --pm-on-fail=ignore

# Publish each package
for pkg_dir in packages/*/; do
  pkg_name=$(basename "$pkg_dir")
  if [[ "$pkg_name" == "oxide-website" || "$pkg_name" == "modules" ]]; then
    echo "Skipping $pkg_name (not for npm)"
    continue
  fi
  echo "Publishing $pkg_name..."
  cd "$pkg_dir"
  npm publish --access public 2>&1 | tail -5
  cd - > /dev/null
done

echo "All packages published!"