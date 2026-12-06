#!/bin/sh
# POSIX sh audit: compress every corpus fixture and report bytes in, bytes out,
# percent saved, and whether sqz fell back to passthrough. Every fixture gets
# its own database so a dedupe hit from an earlier fixture cannot flatter the
# numbers. Against expected.tsv the gate fails on seven things: a fixture
# saving more than two points less than recorded, one that is not recorded,
# a recorded fixture that was not measured, one that fell back to passthrough
# where expected.tsv records none, one that no longer falls back where
# expected.tsv records passthrough, one that saves more than two points more
# than recorded unless listed in MAY_IMPROVE, and an aggregate percent saved
# more than two points below the expected aggregate.
set -eu

: "${SQZ_BIN:=sqz}"
EXPECTED="tests/fixtures/corpus/expected.tsv"
WRITE_EXPECTED=0
: "${MAY_IMPROVE:=}"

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

# The gate must measure sqz, not the caller's shell. An exported SQZ_* knob
# (SQZ_JSON_SUMMARIZE_DEEP, SQZ_JSON_MAX_DEPTH, SQZ_NO_ABBREV, SQZ_NO_JSON,
# SQZ_QUIET) silently changes what a fixture compresses to, so every inherited
# SQZ_* variable except the binary path is dropped and named once.
sqz_bin=$SQZ_BIN
ignored=
for sqz_var in $(env | sed -n 's/^\(SQZ_[A-Za-z0-9_]*\)=.*/\1/p'); do
    [ "$sqz_var" = "SQZ_BIN" ] && continue
    unset "$sqz_var"
    ignored="$ignored $sqz_var"
done
SQZ_BIN=$sqz_bin
if [ -n "$ignored" ]; then
    echo "corpus: ignoring inherited SQZ variables:$ignored"
fi

results=$(mktemp)
trap 'rm -f "$results"' EXIT

printf '%s\t%s\t%s\t%s\t%s\n' \
    fixture bytes_in bytes_out pct_saved fallback > "$results"

aggregate_in=0
aggregate_out=0

for fixture in tests/fixtures/corpus/*; do
    [ -f "$fixture" ] || continue
    filename=$(basename "$fixture")
    if [ "$filename" = "expected.tsv" ]; then
        continue
    fi

    bytes_in=$(wc -c < "$fixture" | tr -d ' ')
    if [ "$bytes_in" -eq 0 ]; then
        echo "corpus: $filename is empty" >&2
        exit 1
    fi
    db=$(mktemp -d)
    stdout_file=$(mktemp)
    stderr_file=$(mktemp)

    if SQZ_DB_PATH="$db/sessions.db" SQZ_NO_DEDUP=1 "$SQZ_BIN" compress --no-cache \
        < "$fixture" > "$stdout_file" 2> "$stderr_file"; then
        bytes_out=$(wc -c < "$stdout_file" | tr -d ' ')
        # Reject a compression that produced nothing or a single bare pointer.
        stdout_content=$(cat "$stdout_file")
        bad_out=""
        if [ "$bytes_out" -eq 0 ]; then
            bad_out="compressed to nothing"
        else
            case "$stdout_content" in
                '§ref:'*'§') bad_out="compressed to a bare §ref" ;;
            esac
        fi
        if [ -n "$bad_out" ]; then
            echo "corpus: $filename $bad_out" >&2
            rm -rf "$db" "$stdout_file" "$stderr_file"
            exit 1
        fi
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
        aggregate_in=$((aggregate_in + bytes_in))
        aggregate_out=$((aggregate_out + bytes_out))
    else
        echo "corpus: $SQZ_BIN failed on $fixture" >&2
        rm -rf "$db" "$stdout_file" "$stderr_file"
        exit 1
    fi

    rm -rf "$db" "$stdout_file" "$stderr_file"
done

if [ "$WRITE_EXPECTED" = "1" ]; then
    tmp_expected="$EXPECTED.tmp"
    cp "$results" "$tmp_expected"
    mv "$tmp_expected" "$EXPECTED"
    cat "$results"
    exit 0
fi

cat "$results"

if [ ! -f "$EXPECTED" ]; then
    echo "corpus: $EXPECTED missing; run with --write-expected" >&2
    exit 1
fi

bad=0

awk -F '\t' -v may_improve="$MAY_IMPROVE" '
    /^#/ || FNR == 1 { next }
    FNR == NR { want[$1] = $4; wantfb[$1] = $5; next }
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
        # Two-sided savings comparison
        gain = $4 - want[$1]
        allowed = index(" " may_improve " ", " " $1 " ")
        if (gain > 2 && allowed == 0) {
            printf "corpus: %s saves %s%%, expected %s%% %s\n", \
                $1, $4, want[$1], "(gained " gain " points)"
            bad = 1
        }
        if ($5 != 0 && wantfb[$1] == 0) {
            printf "corpus: %s fell back to passthrough\n", $1
            bad = 1
        }
        # Two-sided fallback comparison
        if ($5 == 0 && wantfb[$1] != 0) {
            printf "corpus: %s no longer falls back to passthrough\n", $1
            bad = 1
        }
    }
    END { exit bad }
' "$EXPECTED" "$results" || bad=1

awk -F '\t' -v may_improve="$MAY_IMPROVE" '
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
' "$EXPECTED" "$results" || bad=1

set -- $(awk -F '\t' -v may_improve="$MAY_IMPROVE" '
    $1 == "fixture" { next }
    { total_in += $2; total_out += $3 }
    END { printf "%d %d\n", total_in + 0, total_out + 0 }
' "$EXPECTED")
expected_in=$1
expected_out=$2

if [ "$expected_in" -gt 0 ] && [ "$aggregate_in" -gt 0 ]; then
    expected_pct=$(( (expected_in - expected_out) * 100 / expected_in ))
    actual_pct=$(( (aggregate_in - aggregate_out) * 100 / aggregate_in ))
    if [ $((expected_pct - actual_pct)) -gt 2 ]; then
        printf 'corpus: aggregate saves %d%%, expected %d%%\n' \
            "$actual_pct" "$expected_pct"
        bad=1
    fi
fi

exit $bad
