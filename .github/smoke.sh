#!/usr/bin/env bash
# Runs an installed lazy-rspec against a tiny project: the first run must
# execute the spec file and the second must replay it from cache.
set -euo pipefail

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/spec" "$dir/lib"
echo 'module Thing; VALUE = 1; end' > "$dir/lib/thing.rb"
echo '$LOAD_PATH.unshift File.expand_path("../lib", __dir__)' > "$dir/spec/spec_helper.rb"
cat > "$dir/spec/thing_spec.rb" <<'RUBY'
require "spec_helper"
require "thing"
RSpec.describe(Thing) { it("is one") { expect(Thing::VALUE).to eq(1) } }
RUBY

cd "$dir"
# Run from outside any bundle so the installed gem is the one found.
unset BUNDLE_GEMFILE RUBYOPT
run() {
  local out
  # Show the output even when the command fails.
  out=$(lazy-rspec run -- --no-color 2>&1) || { echo "$out"; exit 1; }
  echo "$out"
  grep -q "$1" <<<"$out" || { echo "expected: $1"; exit 1; }
}

run "0 unchanged and replayed from cache, 1 run"
run "1 unchanged and replayed from cache, 0 run"
