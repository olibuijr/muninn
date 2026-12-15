#!/bin/sh
# Enroll bare repo mirrors: install the push hook, then queue a full index of HEAD.
#   backfill.sh [REPO...]     only the named mirrors (enroll or reindex); without names, every mirror
# indexd answers each push with 202 and indexes the queue one repo at a time; this script then
# polls /readyz and prints progress until the queue is empty.
# MUNINN_BACKFILL_MISSING=1 only enrolls mirrors that have no hook yet (muninn-enroll.timer runs that);
# it does not wait. MUNINN_BACKFILL_WAIT=0 never waits, MUNINN_BACKFILL_TIMEOUT (seconds, default
# 21600) bounds the wait.
# Only enabled repos are indexed (MUNINN_INDEX_ONLY seeds them, POST /repos adds more); indexd
# answers {"queued":false} for the others.
ENVF=${MUNINN_ENV_FILE:-$HOME/.config/muninn/index.env}
# The last KEY= line of the env file, without one pair of surrounding quotes (systemd strips them).
setting() { sed -n "s/^$1=//p" "$ENVF" | tail -1 | sed -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"; }
REPOS=${MUNINN_REPOS_DIR:-$(setting MUNINN_REPOS_DIR)}; REPOS=${REPOS:-$HOME/.local/share/muninn/repos}
URL=${MUNINN_INDEXD_URL:-$(setting MUNINN_INDEXD_URL)}; URL=${URL:-http://127.0.0.1:7410}
SECRET=$(setting MUNINN_WEBHOOK_SECRET)
HOOK=$(cd "$(dirname "$0")" && pwd)/hooks/reference-transaction
WAIT=${MUNINN_BACKFILL_WAIT:-1}; [ -n "$MUNINN_BACKFILL_MISSING" ] && WAIT=${MUNINN_BACKFILL_WAIT:-0}
TIMEOUT=${MUNINN_BACKFILL_TIMEOUT:-21600}
if [ $# -gt 0 ]; then set -- $(for r in "$@"; do echo "$REPOS/$r.git"; done); else set -- "$REPOS"/*.git; fi
queued=0
for d in "$@"; do
  repo=$(basename "$d" .git)
  [ -d "$d" ] || { echo "$repo: no mirror at $d"; continue; }
  [ -n "$MUNINN_BACKFILL_MISSING" ] && [ -e "$d/hooks/reference-transaction" ] && continue
  ln -sfn "$HOOK" "$d/hooks/reference-transaction"
  ref=$(git -C "$d" symbolic-ref -q HEAD) || continue
  after=$(git -C "$d" rev-parse -q --verify "$ref") || continue
  # An empty "before" asks for a full walk of the tree (unchanged files are skipped by hash).
  body=$(printf '{"ref":"%s","before":"","after":"%s","repository":{"name":"%s"}}' "$ref" "$after" "$repo")
  sig=$(printf '%s' "$body" | openssl dgst -sha256 -hmac "$SECRET" | sed 's/^.* //')
  out=$(curl -s -m 30 --retry 3 --retry-connrefused --retry-delay 2 -X POST -H "X-Gitea-Signature: $sig" \
    -H 'Content-Type: application/json' -d "$body" "$URL/webhook/push")
  echo "$repo $out"
  case "$out" in *'"queued":true'*) queued=$((queued + 1)) ;; esac
done
[ "$WAIT" = 0 ] || [ "$queued" = 0 ] && exit 0
# /readyz is cached for 5 s; "active":null and "queue":[] together mean the queue drained.
start=$(date +%s)
while :; do
  r=$(curl -s -m 10 "$URL/readyz")
  case "$r" in *'"active":null'*'"queue":[]'*|*'"queue":[]'*'"active":null'*) echo "backfill: queue empty after $(( $(date +%s) - start ))s"; exit 0 ;; esac
  a=$(printf '%s' "$r" | sed -n 's/.*"active":{\([^}]*\)}.*/\1/p')
  rate=$(printf '%s' "$r" | sed -n 's/.*"files_per_min":\([0-9.]*\).*/\1/p')
  eta=$(printf '%s' "$r" | sed -n 's/.*"eta_s":\([0-9a-z]*\).*/\1/p')
  left=$(printf '%s' "$r" | sed -n 's/.*"queued_jobs":\([0-9]*\).*/\1/p')
  echo "backfill: ${a:-starting} | ${left:-?} queued | ${rate:-?} files/min | eta ${eta:-?}s"
  [ $(( $(date +%s) - start )) -ge "$TIMEOUT" ] && { echo "backfill: still busy after ${TIMEOUT}s; check /readyz"; exit 1; }
  sleep 15
done
