-- SQLite3 queries for sqz audit database reporting
-- Run with: sqlite3 -readonly ~/.sqz/sessions.db < scripts/audit/db_report.sql

-- Overall totals
SELECT 
    COUNT(*) as total_rows,
    SUM(tokens_saved) as total_tokens_saved,
    SUM(bytes_in) as total_bytes_in,
    SUM(bytes_out) as total_bytes_out,
    ROUND((1.0 - (SUM(bytes_out) * 1.0 / SUM(bytes_in))) * 100, 2) as overall_pct_saved
FROM sqz_sessions;

-- Per-mode breakdown including rows with NULL cmd_full
SELECT 
    mode,
    COUNT(*) as row_count,
    SUM(tokens_saved) as total_tokens_saved,
    SUM(bytes_in) as total_bytes_in,
    SUM(bytes_out) as total_bytes_out,
    ROUND((1.0 - (SUM(bytes_out) * 1.0 / SUM(bytes_in))) * 100, 2) as pct_saved
FROM sqz_sessions 
GROUP BY mode
ORDER BY total_tokens_saved DESC;

-- Stage frequency (split stages_applied on ',')
WITH stage_counts AS (
    SELECT 
        TRIM(value) as stage,
        COUNT(*) as count
    FROM sqz_sessions,
    json_each(stages_applied) 
    WHERE stages_applied IS NOT NULL
    GROUP BY TRIM(value)
)
SELECT 
    stage,
    count,
    ROUND(count * 100.0 / (SELECT SUM(count) FROM stage_counts), 2) as percentage
FROM stage_counts
ORDER BY count DESC;

-- Regret rates by kind and cmd
SELECT 
    kind,
    cmd_full,
    COUNT(*) as total_requests,
    SUM(CASE WHEN tokens_saved > 0 THEN 1 ELSE 0 END) as successful_compressions,
    ROUND(SUM(CASE WHEN tokens_saved > 0 THEN 1 ELSE 0 END) * 100.0 / COUNT(*), 2) as compression_success_rate
FROM sqz_sessions 
WHERE cmd_full IS NOT NULL
GROUP BY kind, cmd_full
ORDER BY compression_success_rate DESC;

-- Dedup/slice share
SELECT 
    'Deduplication' as type,
    SUM(CASE WHEN deduped = 1 THEN 1 ELSE 0 END) as count,
    ROUND(SUM(CASE WHEN deduped = 1 THEN 1 ELSE 0 END) * 100.0 / COUNT(*), 2) as percentage
FROM sqz_sessions
UNION ALL
SELECT 
    'Slicing' as type,
    SUM(CASE WHEN sliced = 1 THEN 1 ELSE 0 END) as count,
    ROUND(SUM(CASE WHEN sliced = 1 THEN 1 ELSE 0 END) * 100.0 / COUNT(*), 2) as percentage
FROM sqz_sessions;

-- Top 15 rows by tokens_saved
SELECT 
    id,
    cmd_full,
    mode,
    tokens_saved,
    bytes_in,
    bytes_out,
    ROUND((1.0 - (bytes_out * 1.0 / bytes_in)) * 100, 2) as pct_saved
FROM sqz_sessions 
ORDER BY tokens_saved DESC
LIMIT 15;