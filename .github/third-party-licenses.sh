#!/usr/bin/env bash
# Prints the licenses of all libraries built into stw and stellwerkd.
# Usage: third-party-licenses.sh <target>
set -euo pipefail

used=$(cargo tree --locked -p stw -p stellwerkd -e normal --target "$1" --prefix none --no-dedupe -f '{p}' |
  awk '{ print $1, substr($2, 2) }' | sort -u)
packages=$(cargo metadata --locked --format-version 1 | jq -r --arg used "$used" '
  ($used | split("\n")) as $used | .workspace_members as $own | .packages[]
  | select((.id | IN($own[]) | not) and ("\(.name) \(.version)" | IN($used[])))
  | [.name, .version, .license // "", (.manifest_path | rtrimstr("/Cargo.toml")),
     if .source then "https://crates.io/crates/\(.name)/\(.version)"
     else "https://github.com/PunzFlorian/stellwerk/tree/main/vendor/\(.name)" end] | @tsv')

echo "Libraries built into stw and stellwerkd, with their licenses."
echo "The source of each one is at the address below its name."
while IFS=$'\t' read -r name version license dir url; do
  printf '\n%s\n%s %s: %s\n%s\n' \
    ================================================================ \
    "$name" "$version" "$license" "$url"
  files=$(find "$dir" -type f ! -name '*.rs' \( -iname 'licen[sc]e*' -o -iname 'unlicense*' \
    -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' \) | sort)
  if [ -n "$files" ]; then
    while read -r file; do
      printf '\n--- %s\n\n' "${file#"$dir"/}"
      cat "$file"
    done <<<"$files"
  elif [[ $license == *Apache-2.0* ]]; then
    printf '\nThe package has no license file. Used under Apache-2.0, see LICENSE-APACHE.\n'
  else
    echo "$name $version: no license file" >&2
    exit 1
  fi
done <<<"$packages"
