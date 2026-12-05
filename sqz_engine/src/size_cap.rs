pub const DEFAULT_MAX_TOKENS: u32 = 8000;

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) { i -= 1; }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) { i += 1; }
    i
}

/// Offset of the start of the line holding `i`; `0` for the first line.
fn line_start(s: &str, i: usize) -> usize {
    match s[..i.min(s.len())].rfind('\n') {
        Some(off) => off + 1,
        None => 0,
    }
}

/// Offset of the first char after the newline at or after `i`.
fn next_line_start(s: &str, i: usize) -> usize {
    let i = i.min(s.len());
    match s[i..].find('\n') {
        Some(off) => ceil_boundary(s, i + off + 1),
        None => s.len(),
    }
}

/// Snaps the head cut back to the start of its line and the tail cut
/// forward past the newline it landed in, so the middle drop never keeps
/// half a line. Both moves keep strictly less text than the token budget
/// allowed, so the ceiling check in `cap_to_tokens` still holds. A snap
/// that would empty a side (a single very long line) is discarded.
fn snap_cuts(text: &str, head_end: usize, tail_start: usize) -> (usize, usize) {
    let head = line_start(text, head_end);
    let head = if head == 0 { head_end } else { head };
    let tail = next_line_start(text, tail_start);
    let tail = if tail >= text.len() { tail_start } else { tail };
    (head, tail)
}

/// Caps a string to a maximum number of tokens.
/// Returns None if the text is already within the limit or cannot be meaningfully split.
pub fn cap_to_tokens<F>(text: &str, max_tokens: u32, count: F) -> Option<String>
where
    F: Fn(&str) -> u32,
{
    if max_tokens < 64 || count(text) <= max_tokens {
        return None;
    }

    let mut current_max = max_tokens;
    for _ in 0..3 {
        let marker_reserve = 64;
        if current_max <= marker_reserve {
            return None;
        }

        let available = current_max - marker_reserve;
        let head_budget = available / 2;
        let tail_budget = available - head_budget;

        // Head: largest boundary with count(prefix) <= head_budget
        let (mut lo, mut hi) = (0usize, text.len());
        while lo < hi {
            let mid = floor_boundary(text, (lo + hi + 1) / 2);
            if mid <= lo { break; }
            if count(&text[..mid]) <= head_budget { lo = mid; } else { hi = mid - 1; }
        }
        let head_end = floor_boundary(text, lo);

        // Tail: smallest boundary with count(suffix) <= tail_budget
        let (mut lo, mut hi) = (0usize, text.len());
        while lo < hi {
            let mid = ceil_boundary(text, (lo + hi) / 2);
            if mid >= hi { break; }
            if count(&text[mid..]) <= tail_budget { hi = mid; } else { lo = mid + 1; }
        }
        let tail_start = ceil_boundary(text, hi);

        if head_end == 0 || tail_start == text.len() || head_end >= tail_start {
            current_max -= 10;
            continue;
        }

        let (head_end, tail_start) = snap_cuts(text, head_end, tail_start);
        if head_end == 0 || tail_start == text.len() || head_end >= tail_start {
            current_max -= 10;
            continue;
        }

        let omitted_count = text[head_end..tail_start].chars().count();
        let marker = format!(
            "\n[... {} chars omitted: output exceeded the {}-token cap; kept first and last halves ...]\n",
            omitted_count, max_tokens
        );

        let result = format!("{}{}{}", &text[..head_end], marker, &text[tail_start..]);

        if count(&result) <= current_max + 8 {
            return Some(result);
        }

        current_max -= 10;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_counter(s: &str) -> u32 {
        (s.chars().count() as u32 / 4) + 1
    }

    #[test]
    fn test_short_text_unchanged() {
        let text = "Short text";
        assert!(cap_to_tokens(text, 100, mock_counter).is_none());
    }

    #[test]
    fn test_long_text_caps() {
        let text = "a".repeat(1000);
        let capped = cap_to_tokens(&text, 100, mock_counter).expect("Should cap");
        assert!(capped.contains("chars omitted"));
        assert!(mock_counter(&capped) <= 108);
    }

    #[test]
    fn test_multibyte_chars() {
        let text = "🚀".repeat(1000);
        let capped = cap_to_tokens(&text, 100, mock_counter).expect("Should cap");
        assert!(capped.contains("chars omitted"));
        assert!(capped.starts_with('🚀'));
        assert!(capped.ends_with('🚀'));
    }

    #[test]
    fn test_hard_ceiling() {
        let text = "a".repeat(1000);
        let capped = cap_to_tokens(&text, 100, mock_counter).expect("Should cap");
        assert!(mock_counter(&capped) <= 108);
    }

    #[test]
    fn cuts_land_on_line_boundaries() {
        let mut text = String::new();
        for i in 0..400 {
            text.push_str(&format!("line {i} of the listing\n"));
        }
        let capped = cap_to_tokens(&text, 200, mock_counter).expect("Should cap");
        let head = capped.split_once("[... ").expect("marker opens").0;
        let tail = capped.split_once(" ...]\n").expect("marker closes").1;
        assert!(head.ends_with('\n'), "head should end at a line break: {head:?}");
        assert!(tail.starts_with("line "), "tail should start at a line: {tail:?}");
        assert!(mock_counter(&capped) <= 208);
    }

    #[test]
    fn a_single_long_line_still_caps_at_the_ceiling() {
        let text = "x".repeat(1000);
        let capped = cap_to_tokens(&text, 100, mock_counter).expect("Should cap");
        assert!(capped.contains("chars omitted"));
        assert!(mock_counter(&capped) <= 108);
    }

    #[test]
    fn test_large_output_performance() {
        // 1.3MB string. If this is quadratic, it will take seconds.
        // With binary search, it should be near-instant.
        let text = "a".repeat(1_300_000);
        let start = std::time::Instant::now();
        let capped = cap_to_tokens(&text, 8000, |s| (s.len() as u32 / 4) + 1).expect("Should cap");
        let duration = start.elapsed();
        
        assert!(duration.as_millis() < 100, "Capping 1.3MB took too long: {:?}. Binary search likely broken.", duration);
        assert!(capped.contains("chars omitted"));
    }

}
