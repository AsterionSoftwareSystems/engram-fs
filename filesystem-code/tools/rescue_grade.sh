#!/usr/bin/env bash
# Score a rescue run against the manifest the fixtures recorded before damage.
#
#   tools/rescue_grade.sh <outdir> [manifest]
#
# Reports four counts, and the distinction between them is the whole point:
#   exact    — recovered, byte-identical to the original
#   WRONG    — recovered under the right name with the wrong bytes
#   missing  — not recovered at all
#   extra    — produced but not in the manifest (lost+found is reported apart)
#
# A recovery tool that reports WRONG files as successes is worse than one that
# refuses, so this exits non-zero if any file came back with the wrong content.
set -u

OUT="${1:?usage: rescue_grade.sh <outdir> [manifest]}"
MANIFEST="${2:-/tmp/rescue-fixtures/manifest.txt}"

[ -d "$OUT" ] || { echo "no such output directory: $OUT" >&2; exit 2; }
# Recovered content lives under recovered/ so nothing can collide with the
# manifest; a multi-volume run adds one level per volume beneath it.
if [ -d "$OUT/recovered" ]; then
    if [ "$(find "$OUT/recovered" -mindepth 1 -maxdepth 1 -type d | wc -l)" = 1 ] \
       && [ "$(find "$OUT/recovered" -mindepth 1 -maxdepth 1 ! -type d | wc -l)" = 0 ]; then
        OUT="$(find "$OUT/recovered" -mindepth 1 -maxdepth 1 -type d)"
    else
        OUT="$OUT/recovered"
    fi
fi
[ -f "$MANIFEST" ] || { echo "no such manifest: $MANIFEST" >&2; exit 2; }

exact=0; wrong=0; missing=0
declare -a wrong_list=() missing_list=()

while read -r want path; do
    [ -n "$path" ] || continue
    if [ -f "$OUT/$path" ]; then
        got=$(md5sum < "$OUT/$path" | cut -d' ' -f1)
        if [ "$got" = "$want" ]; then
            exact=$((exact + 1))
        else
            wrong=$((wrong + 1)); wrong_list+=("$path")
        fi
    else
        missing=$((missing + 1)); missing_list+=("$path")
    fi
done < "$MANIFEST"

total=$(grep -c . "$MANIFEST")

# Anything produced that the manifest does not name. lost+found is expected
# output for unreachable inodes, so it is counted separately rather than
# held against the run.
lostfound=0
[ -d "$OUT/lost+found" ] && lostfound=$(find "$OUT/lost+found" -type f | wc -l)
extra=$(cd "$OUT" && find . -type f -printf '%P\n' \
        | grep -v '^lost+found/' | sort > /tmp/.rescue_got.$$; \
        cut -d' ' -f3- "$MANIFEST" | sed 's/^ *//' | sort > /tmp/.rescue_want.$$; \
        comm -23 /tmp/.rescue_got.$$ /tmp/.rescue_want.$$ | wc -l)
rm -f /tmp/.rescue_got.$$ /tmp/.rescue_want.$$

printf 'exact:      %3d / %d\n' "$exact" "$total"
printf 'WRONG:      %3d\n' "$wrong"
printf 'missing:    %3d\n' "$missing"
printf 'extra:      %3d\n' "$extra"
printf 'lost+found: %3d file(s)\n' "$lostfound"

if [ "$wrong" -gt 0 ]; then
    printf '\nrecovered with WRONG content:\n'
    printf '  %s\n' "${wrong_list[@]}"
fi
if [ "$missing" -gt 0 ]; then
    printf '\nnot recovered:\n'
    printf '  %s\n' "${missing_list[@]}"
fi

[ "$wrong" -eq 0 ]
