#!/bin/sh
# POSIX sh audit: compress every corpus fixture and report bytes in and out,
# percent saved, and whether sqz fell back to passthrough. Every fixture gets
# a fresh database so a dedupe hit from an earlier fixture cannot flatter the
# numbers. The gate fails when a fixture saves more than two points less than
# expected.tsv records, when a fixture is missing from expected.tsv, or when
# sqz fell back to passthrough on it.
set -eu

: "${SQZ_BIN:=sqz}"
EXPECTED="tests/fixtures/corpus/expected.tsv"
WRITE_EXPECTED=0

while [ $# -gt 0 ]; do
    case "$1" in
        --write-expected) WRITE_EXPECTED=1 ;;
        --expected)
            EXPECTED=$2
            shift
            ;;
        *)
            echo "corpus: unknown option: $1" >&2
            exit 2
            ;;
    esac
    shift
done

results=$(mktemp)
trap 'rm -f "$results"' EXIT

printf '%s\t%s\t%s\t%s\t%s\n' \
    fixture bytes_in bytes_out pct_saved fallback > "$results"

for fixture in tests/fixtures/corpus/*; do
    [ -f "$fixture" ] || continue
    filename=$(basename "$fixture")
    if [ "$filename" = "expected.tsv" ]; then
        continue
    fi

    bytes_in=$(wc -c < "$fixture" | tr -d ' ')
    db=$(mktemp -d)
    stdout_file=$(mktemp)
    stderr_file=$(mktemp)

    if SQZ_DB_PATH="$db/sessions.db" SQZ_NO_DEDUP=1 "$SQZ_BIN" compress --no-cache \
        < "$fixture" > "$stdout_file" 2> "$stderr_file"; then
        bytes_out=$(wc -c < "$stdout_file" | tr -d ' ')
        pct_saved=$(( (bytes_in - bytes_out) * 100 / bytes_in ))
        # A passthrough announcement is a line starting with the [sqz] tag.
        # It goes to stderr only, so counting it here cannot inflate
        # bytes_out the way the merged redirect used to.
        fallback=0
        if grep -q '^\[sqz\]' "$stderr_file"; then
            fallback=1
        fi
        printf '%s\t%d\t%d\t%d\t%d\n' \
            "$filename" "$bytes_in" "$bytes_out" "$pct_saved" "$fallback" \
            >> "$results"
    else
        echo "corpus: $SQZ_BIN failed on $fixture" >&2
        rm -rf "$db" "$stdout_file" "$stderr_file"
        exit 1
    fi

    rm -rf "$db" "$stdout_file" "$stderr_file"
done

if [ "$WRITE_EXPECTED" = "1" ]; then
    cp "$results" "$EXPECTED"
    cat "$results"
    exit 0
fi

cat "$results"

if [ ! -f "$EXPECTED" ]; then
    echo "corpus: $EXPECTED missing; run with --write-expected" >&2
    exit 1
fi

awk -F '\t' '
    /^#/ || FNR == 1 { next }
    FNR == NR { want[$1] = $4; next }
    {
        if (!($1 in want)) {
            printf "corpus: %s is not recorded in expected.tsv\n", $1
            bad = 1
            next
        }
        drop = want[$1] - $4
        if (drop > 2) {
            printf "corpus: %s saves %s%%, expected %s%% (dropped %d points)\n", \
                $1, $4, want[$1], drop
            bad = 1
        }
        if ($5 != 0) {
            printf "corpus: %s fell back to passthrough\n", $1
            bad = 1
        }
    }
    END { exit bad }
' "$EXPECTED" "$results"

# Check for fixtures that are in expected.tsv but not measured (missing from corpus)
awk -F '\t' '
    FNR == 1 { next }
    FNR == NR { want[$1] = 1; next }
    { seen[$1] = 1 }
    END {
        for (f in want) {
            if (!(f in seen)) {
                printf "corpus: %s is recorded in expected.tsv but was not measured\n", f
                bad = 1
            }
        }
        exit bad
    }
' "$EXPECTED" "$results"