#!/usr/bin/env bash
# Puts the program for action.yml at $RUNNER_TEMP/weir/release/weir: that of the release
# with the version of this action, or one built from its source if there is none.
set -euo pipefail

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$GITHUB_ACTION_PATH/Cargo.toml" | head -n 1)
folder="$RUNNER_TEMP/weir/release"

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") target=x86_64-unknown-linux-musl ;;
  "Linux aarch64") target=aarch64-unknown-linux-musl ;;
  "Darwin arm64") target=aarch64-apple-darwin ;;
  "Darwin x86_64") target=x86_64-apple-darwin ;;
  MINGW*" x86_64" | MSYS*" x86_64") target=x86_64-pc-windows-msvc ;;
  *) target= ;;
esac

# GitHub puts an action at _actions/<owner>/<repository>/<ref>. A copy anywhere else can
# hold changes of its own, and so can a fork, whose releases are not those of this one.
path=${GITHUB_ACTION_PATH//\\//}
repository=
case "$path" in
  */_actions/*/*/*) repository=$(cut -d/ -f1,2 <<< "${path##*/_actions/}") ;;
esac

download() {
  # Between two releases the version ends in -dev.
  case "$version" in "" | *-dev) return 1 ;; esac
  if [ -z "$repository" ] || [ -z "$target" ]; then return 1; fi
  local from="https://github.com/$repository/releases/download/v$version" name="weir-$target.tar.gz"
  local work
  work=$(mktemp -d)
  for file in "$name" "$name.sha256"; do
    curl -fsSL --retry 3 --max-time 120 --output "$work/$file" "$from/$file" || return 1
  done
  if command -v sha256sum > /dev/null; then
    (cd "$work" && sha256sum --check --quiet "$name.sha256") || return 1
  else
    (cd "$work" && shasum -a 256 --check --quiet "$name.sha256") || return 1
  fi
  tar -xzf "$work/$name" -C "$work" || return 1
  mkdir -p "$folder"
  cp "$work/weir-$target/weir"* "$folder/" || return 1
  # Also shows that it runs here.
  [ "$("$folder/weir" --version)" = "weir $version" ]
}

if download; then
  echo "weir $version, from its release"
else
  echo "weir $version, built from source"
  cargo build --release --locked --quiet --manifest-path "$GITHUB_ACTION_PATH/Cargo.toml" --target-dir "$RUNNER_TEMP/weir"
fi
