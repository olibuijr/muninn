#!/usr/bin/env bash
# Run every scripts/eval/cases-*.tsv against indexd and print the summary.
#
#   scripts/eval/run.sh [extra muninn eval flags]   # default: --mode all -k 10
#   scripts/eval/run.sh --json /tmp/eval.json -v
#   scripts/eval/run.sh --mode hybrid --min-recall 0.6   # CI gate
#
# MUNINN_INDEXD_URL defaults to http://127.0.0.1:7410; MUNINN_INDEXD_TOKEN is read from
# ~/.config/muninn/index.env when unset. MUNINN_BIN overrides the CLI binary (default: build
# and run it with cargo).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# Reads the KEY=VALUE lines of a systemd EnvironmentFile without running it as shell code (a value
# with spaces needs no quoting there and broke `. index.env`): one pair of surrounding quotes is
# removed, as systemd does, and variables already set in the environment win.
load_env() {
    local line k v
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in '' | '#'* | ';'*) continue ;; esac
        k=${line%%=*} v=${line#*=}
        [[ $k != "$line" && $k =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
        [[ -v $k ]] && continue
        if [[ ${#v} -ge 2 && ( $v == \"*\" || $v == \'*\' ) ]]; then v=${v:1:${#v}-2}; fi
        export "$k=$v"
    done <"$1"
}
if [[ -z "${MUNINN_INDEXD_TOKEN:-}" && -f ~/.config/muninn/index.env ]]; then
  MUNINN_INDEXD_TOKEN=$(load_env ~/.config/muninn/index.env && printf %s "${MUNINN_INDEXD_TOKEN:-}")
  export MUNINN_INDEXD_TOKEN
fi
args=("$@")
[[ " ${args[*]} " == *" --mode "* ]] || args+=(--mode all)
[[ " ${args[*]} " == *" -k "* ]] || args+=(-k 10)
if [[ -n "${MUNINN_BIN:-}" ]]; then
  bin=("$MUNINN_BIN")
else
  bin=(cargo run -q --release --manifest-path "$root/Cargo.toml" -p muninn-cli --)
fi
cases=()
for f in "$here"/cases-*.tsv; do
  cases+=("$f")
done
exec "${bin[@]}" eval "${cases[@]}" "${args[@]}"
