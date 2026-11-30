-- SQLite3 queries for sqz audit database reporting
-- Run with: sqlite3 -readonly $db < scripts/audit/db_report.sql

-- Overall totals
SELECT 
    COUNT(*) as total_rows,
    SUM(tokens_original) as total_tokens_original,
    SUM(tokens_compressed) as total_tokens_compressed,
    ROUND((1.0 - (SUM(tokens_compressed) * 1.0 / SUM(tokens_original))) * 100, 2) as overall_pct_saved
FROM compression_log;

-- Per-mode breakdown 
SELECT 
    mode,
    COUNT(*) as row_count,
    SUM(tokens_original) as total_tokens_original,
    SUM(tokens_compressed) as total_tokens_compressed,
    ROUND((1.0 - (SUM(tokens_compressed) * 1.0 / SUM(tokens_original))) * 100, 2) as pct_saved
FROM compression_log 
GROUP BY mode
ORDER BY total_tokens_original DESC;

-- Stage frequency (split stages_applied on ',')
WITH RECURSIVE split(stages, rest) AS (
    SELECT '', stages_applied || ',' FROM compression_log WHERE stages_applied IS NOT NULL
    UNION ALL
    SELECT 
        TRIM(SUBSTR(rest, 1, INSTR(rest, ',') - 1)),
        SUBSTR(rest, INSTR(rest, ',') + 1)
    FROM split
    WHERE rest != ''
),
stage_counts AS (
    SELECT TRIM(stages) as stage, COUNT(*) as count
    FROM split 
    WHERE stages != '' AND stages IS NOT NULL
    GROUP BY TRIM(stages)
)
SELECT 
    stage,
    count,
    ROUND(count * 100.0 / (SELECT SUM(count) FROM stage_counts), 2) as percentage
FROM stage_counts
ORDER BY count DESC;

-- Regret rates - not applicable since we don't have regret_log in this context
-- Dedup/slice share
SELECT 
    'Deduplication' as type,
    SUM(CASE WHEN stages_applied LIKE '%dedup%' THEN 1 ELSE 0 END) as count,
    ROUND(SUM(CASE WHEN stages_applied LIKE '%dedup%' THEN 1 ELSE 0 END) * 100.0 / COUNT(*), 2) as percentage
FROM compression_log
UNION ALL
SELECT 
    'Slicing' as type,
    SUM(CASE WHEN stages_applied LIKE '%slice%' THEN 1 ELSE 0 END) as count,
    ROUND(SUM(CASE WHEN stages_applied LIKE '%slice%' THEN 1 ELSE 0 END) * 100.0 / COUNT(*), 2) as percentage
FROM compression_log;

-- Top 15 rows by tokens_saved (where tokens_original > tokens_compressed)
SELECT 
    id,
    cmd_full,
    mode,
    tokens_original,
    tokens_compressed,
    ROUND((1.0 - (tokens_compressed * 1.0 / tokens_original)) * 100, 2) as pct_saved
FROM compression_log 
WHERE tokens_compressed < tokens_original
ORDER BY (tokens_original - tokens_compressed) DESC
LIMIT 15;