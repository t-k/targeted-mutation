#!/usr/bin/env bash
# Checks every formal artifact: TLC on each TLA+ model, Lean on the planner proofs, and
# each PICT table against what its model generates.
#
# Needs java, pict and elan (or lean) on the machine, and:
#   TLA_JAR         path of tla2tools.jar (required)
#   LEAN_TOOLCHAIN  toolchain to run Lean with (default: leanprover/lean4:v4.36.0)
#   TLC_WORKERS     TLC worker threads (default: 2)
set -euo pipefail
cd "$(dirname "$0")/.."

: "${TLA_JAR:?set TLA_JAR to the path of tla2tools.jar}"
[ -f "$TLA_JAR" ] || { echo "no file at TLA_JAR=$TLA_JAR" >&2; exit 1; }
LEAN_TOOLCHAIN="${LEAN_TOOLCHAIN:-leanprover/lean4:v4.36.0}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failed=0

# TLC, in a copy, so that its states/ and trace files stay out of the repository.
cp -R formal/tla "$tmp/tla"
for tla in "$tmp"/tla/*.tla; do
  name="$(basename "$tla" .tla)"
  if [ ! -f "$tmp/tla/$name.cfg" ]; then
    echo "TLC $name: no $name.cfg" >&2; failed=1; continue
  fi
  # A configuration without an invariant or a property checks nothing.
  if ! grep -Eq '^(INVARIANTS?|PROPERT(Y|IES))' "$tmp/tla/$name.cfg"; then
    echo "TLC $name: $name.cfg names no invariant and no property" >&2; failed=1; continue
  fi
  if (cd "$tmp/tla" && java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC -workers "${TLC_WORKERS:-2}" \
        -config "$name.cfg" "$name.tla") > "$tmp/$name.log" 2>&1 \
      && grep -q 'No error has been found' "$tmp/$name.log"; then
    echo "TLC $name: ok ($(sed -n 's/^\([0-9]* states generated, [0-9]* distinct states found\).*/\1/p' "$tmp/$name.log" | tail -1))"
  else
    echo "TLC $name: FAILED" >&2; tail -30 "$tmp/$name.log" >&2; failed=1
  fi
done

# Negative TLC checks: each config under formal/tla/negative/<Module>_<Variant>.cfg
# must declare `\* EXPECT_VIOLATED: <InvariantName>` and TLC must violate that exact invariant.
if [ -d "$tmp/tla/negative" ]; then
  neg_checked=0
  for ncfg in "$tmp"/tla/negative/*.cfg; do
    [ -f "$ncfg" ] || continue
    neg_checked=$((neg_checked + 1))
    nbase="$(basename "$ncfg" .cfg)"
    module="${nbase%%_*}"
    expected="$(sed -n 's/^\\\* EXPECT_VIOLATED:[[:space:]]*\([A-Za-z0-9_]*\).*/\1/p' "$ncfg" | head -1)"
    if [ -z "$expected" ] || [ ! -f "$tmp/tla/$module.tla" ]; then
      echo "TLC negative $nbase: missing EXPECT_VIOLATED or $module.tla" >&2; failed=1; continue
    fi
    if (cd "$tmp/tla" && java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC -workers "${TLC_WORKERS:-2}" \
          -config "negative/$nbase.cfg" "$module.tla") > "$tmp/neg-$nbase.log" 2>&1; then
      echo "TLC negative $nbase: FAILED (expected violation of $expected, but TLC passed)" >&2
      failed=1
    elif grep -q "Error: Invariant $expected is violated\." "$tmp/neg-$nbase.log"; then
      echo "TLC negative $nbase: ok (violated $expected as expected)"
    else
      echo "TLC negative $nbase: FAILED (did not violate $expected)" >&2
      tail -30 "$tmp/neg-$nbase.log" >&2
      failed=1
    fi
  done
  if [ "$neg_checked" -eq 0 ]; then
    echo "TLC negative: no negative .cfg files found under formal/tla/negative" >&2; failed=1
  fi
fi

# Lean: no proof is left open, and the file checks.
for lean in formal/lean/*.lean; do
  if grep -nE '\b(sorry|admit|native_decide)\b|^axiom ' "$lean"; then
    echo "Lean $lean: has an open proof or an axiom" >&2; failed=1
  fi
  if command -v elan >/dev/null; then run=(elan run "$LEAN_TOOLCHAIN" lean)
  elif [ -x "$HOME/.elan/bin/elan" ]; then run=("$HOME/.elan/bin/elan" run "$LEAN_TOOLCHAIN" lean)
  else run=(lean); fi
  if "${run[@]}" "$lean"; then echo "Lean $(basename "$lean"): ok"
  else echo "Lean $lean: FAILED" >&2; failed=1; fi
done

# PICT: a table under tests/data covers its model. Which rows PICT picks differs between
# builds of the same version (macOS and Linux), so the table is not compared with a fresh
# one: the model is generated with the table as its seed, and PICT must give back the
# table's rows and no other (it drops a row that a constraint excludes, and adds rows for
# combinations the table leaves out).
# The order of a model under formal/pict is the one formal/README.md lists; the models
# kept beside their tables under tests/data are pairwise.
check_table() { # model seed order table
  local out
  out="$tmp/$(basename "$4").new"
  # A model that pict cannot generate from is named with pict's own message, and the other
  # models are still checked.
  if ! pict "$1" "/o:$3" "/e:$4" > "$out" 2> "$out.err"; then
    failed=1
    echo "PICT $(basename "$1"): FAILED (pict exited with an error)" >&2
    cat "$out.err" >&2 || true
    return 0
  fi
  if [ "$(tr -d '\r' < "$out" | LC_ALL=C sort)" = "$(tr -d '\r' < "$4" | LC_ALL=C sort)" ]; then
    echo "PICT $(basename "$1"): ok (order $3, $(($(wc -l < "$4") - 1)) rows)"
  else
    echo "PICT $(basename "$1"): $4 does not cover the model, or has a row the model excludes" >&2; failed=1
  fi
  # PICT leaves out a seed row that a constraint excludes, without a word: every
  # mandatory combination must be in the table.
  if [ -f "$2" ] && ! seeds_in_table "$2" "$4"; then
    echo "PICT $(basename "$1"): a seed row of $2 is not in $4" >&2; failed=1
  fi
}
# Every row of a seed file (empty cells match anything) is a row of the table.
seeds_in_table() { # seed table
  python3 - "$1" "$2" <<'PY'
import sys
def rows(path):
    lines = [l.rstrip("\r\n") for l in open(path, encoding="utf-8") if l.strip()]
    head = lines[0].split("\t")
    return head, [dict(zip(head, l.split("\t"))) for l in lines[1:]]
_, seeds = rows(sys.argv[1])
_, table = rows(sys.argv[2])
missing = [s for s in seeds
           if not any(all(v == "" or t.get(k) == v for k, v in s.items()) for t in table)]
for s in missing:
    print("  missing seed row:", "\t".join(s.values()), file=sys.stderr)
sys.exit(1 if missing else 0)
PY
}
for model in formal/pict/*.pict; do
  name="$(basename "$model" .pict)"
  order="$(sed -n "s/^| \`$name\.pict\` | \([0-9]\)-way.*/\1/p" formal/README.md | head -1)"
  if [ -z "$order" ]; then echo "PICT $name: formal/README.md lists no order" >&2; failed=1; continue; fi
  if [ ! -f "tests/data/$name.pict.tsv" ]; then echo "PICT $name: no tests/data/$name.pict.tsv" >&2; failed=1; continue; fi
  check_table "$model" "formal/pict/$name.seed.tsv" "$order" "tests/data/$name.pict.tsv"
done
for model in tests/data/*.pict; do
  name="$(basename "$model" .pict)"
  table="tests/data/$name.pict.tsv"
  [ -f "$table" ] || table="tests/data/$name.tsv"
  if [ ! -f "$table" ]; then echo "PICT $name: no table" >&2; failed=1; continue; fi
  check_table "$model" "tests/data/$name.seed.tsv" 2 "$table"
done

if [ "$failed" -ne 0 ]; then echo "formal checks failed" >&2; exit 1; fi
echo "formal checks passed"
