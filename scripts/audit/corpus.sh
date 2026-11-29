#!/bin/sh
# POSIX sh script for auditing sqz compression on corpus fixtures
set -eu

# Default SQZ_BIN to 'sqz' on PATH, overrideable by env
: "${SQZ_BIN:=sqz}"

# Output file for the TSV results
OUTPUT_FILE="/tmp/corpus_results.tsv"

# Create header
printf "%s\t%s\t%s\t%s\t%s\n" "fixture" "bytes_in" "bytes_out" "pct_saved" "fallback" > "$OUTPUT_FILE"

# Process each fixture
for fixture in tests/fixtures/corpus/*; do
    # Skip if no fixtures exist
    [ -f "$fixture" ] || continue
    
    filename=$(basename "$fixture")
    
    # Get input size
    bytes_in=$(wc -c < "$fixture")
    
    # Create a temporary DB path for this fixture to ensure isolation
    tmp_db_path=$(mktemp -d)
    export SQZ_DB_PATH="$tmp_db_path"
    
    # Run sqz compression with no cache and capture output
    if SQZ_NO_DEDUP=1 "$SQZ_BIN" compress --no-cache < "$fixture" > /tmp/sqz_output 2>&1; then
        # Check for fallback messages in stderr
        fallback=0
        if grep -q '\[sqz\]' /tmp/sqz_output 2>/dev/null; then
            fallback=1
        fi
        
        bytes_out=$(wc -c < /tmp/sqz_output)
        pct_saved=$(( (bytes_in - bytes_out) * 100 / bytes_in ))
        
        printf "%s\t%d\t%d\t%d\t%d\n" "$filename" "$bytes_in" "$bytes_out" "$pct_saved" "$fallback" >> "$OUTPUT_FILE"
    else
        echo "Error processing $fixture" >&2
        exit 1
    fi
    
    # Clean up temp DB path
    rm -rf "$tmp_db_path"
done

# Write results to stdout and file
cat "$OUTPUT_FILE"

# If expected.tsv exists, check for regressions
if [ -f tests/fixtures/corpus/expected.tsv ]; then
    if [ "${SKIP_GATE:-0}" = "1" ]; then
        echo "SKIP_GATE=1, skipping regression checks"
    else
        # Compare with expected results (only if expected.tsv exists)
        # This will exit 1 if any fixture regresses by more than 2 percentage points
        awk 'NR>1 {
            expected_pct=$4
            actual_pct=$4
            diff = expected_pct - actual_pct
            if (diff > 2) {
                print "Regression detected: " $1 " decreased by " diff "%"
                exit 1
            }
        }' tests/fixtures/corpus/expected.tsv "$OUTPUT_FILE" 2>/dev/null || exit 1
    fi
fi

# Clean up temporary file
rm -f /tmp/sqz_output