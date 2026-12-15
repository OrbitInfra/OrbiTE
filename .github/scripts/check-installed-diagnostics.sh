#!/usr/bin/env bash
set -euo pipefail
out=$1
mkdir -p "$out"
# Cargo normalizes archive mtimes. Give same-version, different-commit packages
# fresh sources and artifacts even when a developer exports CARGO_TARGET_DIR.
mkdir "$out/crate" "$out/target"
target=$(cargo metadata --locked --format-version 1 --no-deps | jq -r .target_directory)
version=$(cargo metadata --locked --format-version 1 --no-deps | jq -r '.packages[0].version')
mapfile -t patch_args < <(python3 -c '
import json, tomllib
patches = tomllib.load(open("Cargo.toml", "rb")).get("patch", {}).get("crates-io", {})
for dep, spec in patches.items():
    if isinstance(spec, dict) and "git" in spec:
        for k, v in spec.items():
            print("--config")
            print(f"patch.crates-io.{dep}.{k}={json.dumps(v)}")
')
cargo package --locked --no-verify "${patch_args[@]}"
tar -xf "$target/package/orbite-$version.crate" -C "$out/crate"
crate="$out/crate/orbite-$version"
cargo install --locked --offline --path "$crate" --target-dir "$out/target" --root "$out/install" --bin orbite "${patch_args[@]}"
strace -f -qq -e trace=network,clone,clone3 -o "$out/syscalls" "$out/install/bin/orbite" diagnostics version --json > "$out/version.json"
test ! -s "$out/syscalls"
commit=$(git rev-parse HEAD)
jq -e --arg commit "$commit" --arg version "$version" '.command=="version" and .build.commit==$commit and .build.version==$version and .build.features.cuda==false and .checks[0].outcome=="pass"' "$out/version.json"
