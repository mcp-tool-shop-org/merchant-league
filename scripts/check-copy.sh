#!/usr/bin/env bash
# A tripwire: fails when player-facing text (the crates, the README, SECURITY.md,
# the docs and the site) frames the game as real money.
#
# Game words are fine, including ordinary trading language: "buy in Varn",
# "sell at a profit", "a profitable route" are about goods and marks (the
# Director ruled on 2026-11-14 that trading words are game language). What is
# banned is language that frames the game as earning, paying out, wagering
# or withdrawing money, "real profit", or a price in a real currency. Saying
# there is no real money is allowed.
#
# This is a tripwire, not a proof: a word list can't catch every phrasing.
# Review is the rest of the check. There is no allow marker: a line that
# trips this is reworded. scripts/test-guards.sh plants every pattern below,
# and near misses that must pass.
#
# A phrase split across two lines is caught: each pair of adjacent lines is
# checked joined. "pay out" is caught even in "pay out of your purse"; game
# copy says "pay from".
#
# Third-party licence files under crates/ (and vendored crates under repo-root
# vendor/, such as vendor/xrpl-rust/LICENSE and vendor/xrpl-rust/LICENSE-rippled,
# which also live outside player-facing roots) are skipped, because their text
# must stay verbatim (ISC asks that its notice appear unchanged in every
# copy) and they are not player-facing. Only these exact names are skipped:
# LICENSE, LICENSE.md, LICENSE.txt, LICENSE-MIT, LICENSE-APACHE,
# LICENSE-xrpl.js (the xrpl.js notice beside its test vectors) and
# LICENSE-rippled (rippled's notice, for ported code). Any other
# name, such as LICENSE-notes.md, is checked. A new licence file's exact
# name is added here.
#
# Recorded AI play is skipped too (the Publisher, 2026-11-15): the paper
# test's referee logs and metrics, docs/paper-test/game-NN/log.md and
# metrics.md. They quote what AI seats wrote, verbatim; that text is quoted,
# not authored, and rewording it would falsify the record. Only those two
# exact names in a two-digit game folder are skipped. The game's setup,
# score, cards and every other file under docs/ are checked, as is the
# README.
set -euo pipefail
for arg in "$@"; do
  case "$arg" in
    --help|-h)
      cat <<'EOF'
Usage: bash scripts/check-copy.sh [--help|-h]

Scan crates/, docs/, site/src/, README.md, and SECURITY.md for disallowed real-currency phrasing.
Exits 0 if clean, 1 if violations are found.
EOF
      exit 0
      ;;
  esac
done
cd "$(dirname "$0")/.."

sep='[[:space:]_-]'
wb='(^|[^[:alnum:]_])'
we='($|[^[:alnum:]_])'
money='(money|cash|prizes?|rewards?|xrp|dollars?|euros?)'

banned=(
  "${wb}buy[_-]ins?${we}"                                                    # buy-in, buy_in
  "${wb}(xrp|[0-9]+)${sep}+buy${sep}+in${we}"                                # a 50 XRP buy in
  "${wb}buy${sep}+in${sep}+(fee|to${sep}+join|price|cost)"                   # buy in to join, buy in fee
  "${wb}cash(es|ed|ing)?${sep}*outs?${we}"                                   # cash out, cashed  out, cashout
  "${wb}cash${sep}+prizes?${we}"
  "${wb}for${sep}+cash${we}"
  "${wb}(pay|pays|paying|paid)${sep}*outs?${we}"                             # payout, pays out, paid_out
  "${wb}invest(s|ed|ing|ment|ments|or|ors)?${we}"                            # invest, investor
  "${wb}wallet${sep}*values?${we}"                                           # wallet value, walletValue
  "${wb}withdr(aw|aws|awing|awn|ew)${sep}+([a-z]+${sep}+)?(funds|money|xrp|winnings)${we}"  # withdraw your funds
  "${wb}deposit(s|ed|ing)?${sep}+([a-z]+${sep}+)?(funds|money|xrp)${we}"     # deposit XRP
  "${wb}wager(s|ed|ing)?${we}"
  "${wb}jackpots?${we}"
  "${wb}real${sep}*money${we}"                                               # real money (disclaimers excepted)
  "${wb}real${sep}+profits?${we}"                                           # real profit: banned under the ruling
  "${wb}prize${sep}+money${we}"
  "${wb}(earn|earns|earned|earning|make|makes|made|making|win|wins|won|winning)${sep}+(real${sep}+)?money${we}"
  "${wb}(earn|earns|earned|earning|make|makes|made|making|win|wins|won|winning)${sep}+real${sep}+${money}${we}"
  "\\\$${sep}*[0-9]"                                                   # \$5
  # A currency code only next to an amount: XRPL test data uses USD as an
  # ordinary ledger currency code ("currency": "USD"), which isn't a price.
  "${wb}[0-9]+${sep}*(usd|eur|gbp)${we}"                                     # 5 USD
  "${wb}(usd|eur|gbp)${sep}*[0-9]"                                        # USD 5
  "[0-9]${sep}*(dollars?|euros?)${we}"                                    # 5 dollars
  "${wb}(for|into|to)${sep}+(dollars|euros|usd|eur|gbp)${we}"               # sell marks for dollars, for USD
  # Alternation, not a bracket: where grep reads bytes, a bracket of
  # multi-byte symbols would match any of their bytes, such as the first
  # byte of an ellipsis.
  "(€|£)"
)
pattern=$(IFS='|'; echo "${banned[*]}")

# Saying there is no real money: no, not, never, without, not for.
disclaimer="${wb}(no|not|never|without)(${sep}+for)?${sep}+real${sep}*money${we}"

# The files: the crates, the docs, the site's source (site/src: the landing
# page and the handbook), the README and SECURITY.md, less the licence files
# and the recorded play.
licence='^(crates|vendor)/(.*/)?(LICENSE|LICENSE\.md|LICENSE\.txt|LICENSE-MIT|LICENSE-APACHE|LICENSE-xrpl\.js|LICENSE-rippled)$'
recorded='^docs/paper-test/game-[0-9]{2}/(log|metrics)\.md$'

tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT

roots=()
for d in crates docs site/src; do
  [ -d "$d" ] && roots+=("$d")
done
if [ "${#roots[@]}" -eq 0 ]; then
  echo "[check-copy] FAIL: no target directories (crates/, docs/, site/src/) found." >&2
  exit 1
fi

{
  find "${roots[@]}" -type f -print0
  [ -f README.md ] && printf '%s\0' README.md
  [ -f SECURITY.md ] && printf '%s\0' SECURITY.md
} > "$tmp_dir/all.nul"

: > "$tmp_dir/files.nul"
while IFS= read -r -d '' f; do
  [ -z "$f" ] && continue
  if [[ "$f" =~ $licence ]] && [[ ! "$f" =~ \.[rR][sS]$ ]]; then
    continue
  fi
  if [[ "$f" =~ $recorded ]]; then
    continue
  fi
  printf '%s\0' "$f" >> "$tmp_dir/files.nul"
done < "$tmp_dir/all.nul"

if [ ! -s "$tmp_dir/files.nul" ]; then
  echo "[check-copy] FAIL: no candidate files matched for scanning." >&2
  exit 1
fi

# Text files only.
xargs -0 bash -c '
  [ "$#" -eq 0 ] && exit 0
  rc=0
  out=$(grep -lI -- "" "$@") || rc=$?
  if [ "$rc" -gt 1 ]; then
    echo "[check-copy] ERROR: text-file grep exited with code $rc" >&2
    exit 255
  fi
  if [ -n "$out" ]; then
    while IFS= read -r match; do
      [ -n "$match" ] && printf "%s\0" "$match"
    done <<< "$out"
  fi
' _ < "$tmp_dir/files.nul" > "$tmp_dir/text.nul"

if [ ! -s "$tmp_dir/text.nul" ]; then
  echo "[check-copy] FAIL: zero readable text files found." >&2
  exit 1
fi

{
  # Each line, then each pair of adjacent lines joined with a space.
  xargs -0 bash -c '
    pat=$1; shift
    [ "$#" -eq 0 ] && exit 0
    rc=0
    grep -nHiE -e "$pat" -- "$@" || rc=$?
    if [ "$rc" -gt 1 ]; then
      echo "[check-copy] ERROR: line grep exited with code $rc" >&2
      exit 255
    fi
  ' _ "$pattern" < "$tmp_dir/text.nul"
  xargs -0 awk 'FNR > 1 { print FILENAME ":" FNR - 1 ":" prev " " $0 } { prev = $0 }' < "$tmp_dir/text.nul" \
    | {
      rc=0
      grep -iE -e "$pattern" || rc=$?
      if [ "$rc" -gt 1 ]; then
        echo "[check-copy] ERROR: adjacent-line grep exited with code $rc" >&2
        exit 2
      fi
    }
} > "$tmp_dir/candidates.txt"

hits=$(
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    # Drop the disclaimers, then see whether anything banned is left.
    rest=$(printf '%s\n' "$line" | awk -v pat="$disclaimer" '{
      s = tolower($0)
      out = ""
      while (match(s, pat)) {
        m = substr(s, RSTART, RLENGTH)
        lead = (substr(m, 1, 1) ~ /[^[:alnum:]_]/) ? substr(m, 1, 1) : ""
        trail = (length(m) > 1 && substr(m, length(m), 1) ~ /[^[:alnum:]_]/) ? substr(m, length(m), 1) : ""
        out = out substr(s, 1, RSTART - 1) lead
        s = trail substr(s, RSTART + RLENGTH)
      }
      print out s
    }') || exit $?
    rc=0
    printf '%s\n' "$rest" | grep -qiE -e "$pattern" || rc=$?
    if [ "$rc" -eq 0 ]; then
      printf '%s\n' "$line"
    elif [ "$rc" -gt 1 ]; then
      echo "[check-copy] ERROR: disclaimer-filtered grep exited with code $rc" >&2
      exit "$rc"
    fi
  done < "$tmp_dir/candidates.txt" | sort -u
)

if [ -n "$hits" ]; then
  echo "[check-copy] FAIL: real-money language in player-facing text. Use game words instead."
  echo "$hits"
  exit 1
fi

echo "[check-copy] OK: no real-money language in crates/, docs/, site/src, README.md or SECURITY.md."
