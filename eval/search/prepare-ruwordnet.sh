#!/usr/bin/env bash
set -euo pipefail

url=https://github.com/avidale/python-ruwordnet/releases/download/0.0.4/ruwordnet-2021.db
sha=584892becc590ab287aa5eb407204962f8ccb58283482fbbbe9e1a75b6d1bd53
output=${RUWORDNET_DB:-${XDG_CACHE_HOME:-$HOME/.cache}/briefly-searcher/ruwordnet-2021.db}
source_file=${1:-}
verify() { printf '%s  %s\n' "$sha" "$1" | sha256sum --check --status; }
if [[ -z "$source_file" && -f "$output" ]] && verify "$output"; then
    printf '%s\n' "$output"
    exit 0
fi
mkdir -p -- "$(dirname -- "$output")"
tmp=$(mktemp -- "${output}.XXXXXXXX")
trap 'rm -f -- "$tmp"' EXIT
if [[ -n "$source_file" ]]; then
    cp -- "$source_file" "$tmp"
else
    curl --fail --location --retry 2 --max-time 600 --output "$tmp" "$url"
fi
verify "$tmp" || { printf 'RuWordNet: SHA-256 не совпал\n' >&2; exit 1; }
mv -T -- "$tmp" "$output"
printf '%s\n' "$output"
