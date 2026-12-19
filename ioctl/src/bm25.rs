// Modified in OxMCP.
use std::collections::HashMap;

/// Passages shown when a caller does not choose a limit.
pub const DEFAULT_LIMIT: usize = 3;
pub(crate) const AUTO_LIMIT: usize = 4 * 1024 * 1024;
const MAX_WORDS: usize = 64;
const MAX_BYTES: usize = 1500;
const MAX_PASSAGES: usize = 131_072;

struct Passage<'a> {
    first: usize,
    last: usize,
    body: &'a str,
    heading: &'a str,
}

// Keep adjacent short paragraphs together, but never cross a Markdown heading.
// A long line may produce several passages with the same line number.
fn passages(mut text: &str) -> impl Iterator<Item = Passage<'_>> {
    let mut line = 1;
    let mut heading = "";
    std::iter::from_fn(move || {
        while let Some(rest) = text.strip_prefix('\n') {
            text = rest;
            line += 1;
        }
        if text.is_empty() {
            return None;
        }
        let first = line;
        let mut end = 0;
        let mut last = line;
        let window = &text[..text.floor_char_boundary(text.len().min(MAX_BYTES + 4))];
        for part in window.split_inclusive('\n') {
            let title = part.starts_with('#') && part.trim_start_matches('#').starts_with(' ');
            if end > 0
                && (title || end + part.len() > MAX_BYTES || (end >= 300 && part.trim().is_empty()))
            {
                break;
            }
            if title {
                heading = part[..part.floor_char_boundary(part.len().min(256))].trim();
            }
            last = line;
            if part.len() > MAX_BYTES {
                end = part.floor_char_boundary(MAX_BYTES);
                break;
            }
            end += part.len();
            line += usize::from(part.ends_with('\n'));
        }
        let (body, rest) = text.split_at(end);
        text = rest;
        Some(Passage {
            first,
            last,
            body: body.trim(),
            heading,
        })
    })
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|word| {
            for suffix in ["ing", "ed", "es", "s"] {
                if let Some(base) = word.strip_suffix(suffix)
                    && base.len() >= 3
                    && word.is_ascii()
                {
                    return base;
                }
            }
            word
        })
}

/// Appends `text` with control and bidirectional format characters escaped.
pub fn append_visible(shown: &mut String, text: &str) {
    for ch in text.chars() {
        let hidden = ch.is_control()
            || matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}');
        if hidden {
            shown.extend(ch.escape_default());
        } else {
            shown.push(ch);
        }
    }
}

struct Hit<'a> {
    passage: Passage<'a>,
    length: usize,
    frequency: Vec<u16>,
    score: f64,
}

struct Ranking<'a> {
    count: usize,
    words: usize,
    hits: Vec<Hit<'a>>,
}

fn rank<'a>(text: &'a str, query: &str) -> Result<Ranking<'a>, String> {
    let query = query.to_lowercase();
    let mut ids = HashMap::new();
    for word in words(&query) {
        let next = ids.len();
        ids.entry(word).or_insert(next);
        if ids.len() > MAX_WORDS {
            return Err(format!("BM25 accepts at most {MAX_WORDS} distinct words"));
        }
    }
    if ids.is_empty() {
        return Err("BM25 needs at least one word".into());
    }
    let mut df = vec![0usize; ids.len()];
    let mut hits = Vec::new();
    let mut total = 0;
    let mut count = 0;
    let mut frequency = vec![0u16; ids.len()];
    for passage in passages(text) {
        if passage.body.is_empty() {
            continue;
        }
        if count == MAX_PASSAGES {
            return Err(format!("BM25 supports up to {MAX_PASSAGES} passages"));
        }
        let body = passage.body.to_lowercase();
        let heading = passage.heading.to_lowercase();
        frequency.fill(0);
        let mut length = 0;
        for word in words(&body).chain(words(&heading)) {
            length += 1;
            if let Some(&i) = ids.get(word) {
                frequency[i] += 1;
            }
        }
        if length == 0 {
            continue;
        }
        total += length;
        count += 1;
        if frequency.iter().all(|&n| n == 0) {
            continue;
        }
        for (n, &tf) in df.iter_mut().zip(&frequency) {
            *n += usize::from(tf != 0);
        }
        hits.push(Hit {
            passage,
            length,
            frequency: frequency.clone(),
            score: 0.0,
        });
    }
    let n = count as f64;
    let idf: Vec<_> = df
        .iter()
        .map(|&d| ((n + 1.0) / (d as f64 + 0.5)).ln())
        .collect();
    let average = total as f64 / n.max(1.0);
    for hit in &mut hits {
        let norm = 1.5 * (0.25 + 0.75 * hit.length as f64 / average);
        hit.score = hit
            .frequency
            .iter()
            .zip(&idf)
            .map(|(&tf, weight)| {
                let tf = f64::from(tf);
                weight * (tf * 2.5) / (tf + norm)
            })
            .sum();
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(Ranking {
        count,
        words: ids.len(),
        hits,
    })
}

fn format(count: usize, found: usize, shown: &[&Hit]) -> String {
    let mut out = format!("passages={count} matches={found} shown={}", shown.len());
    for hit in shown {
        let p = &hit.passage;
        out.push_str(&format!("\n{}-{}:", p.first, p.last));
        append_visible(&mut out, &p.body.lines().collect::<Vec<_>>().join(" "));
    }
    out
}

/// Ranks the passages of `bytes` against the words of `terms` and formats the best `limit`.
/// `literal` is the first literal hit as a line number and its visible text; a single-line
/// top passage identical to it yields an empty string.
pub fn search(
    bytes: &[u8],
    terms: &[String],
    limit: usize,
    literal: Option<(u64, &str)>,
) -> Result<String, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "BM25 requires UTF-8 text")?;
    let ranking = rank(text, &terms.join(" "))?;
    if let Some((number, shown)) = literal {
        let Some(hit) = ranking.hits.first() else {
            return Ok(String::new());
        };
        let p = &hit.passage;
        if p.first == p.last && number == p.first as u64 {
            let mut visible = String::new();
            append_visible(&mut visible, p.body);
            if visible == shown {
                return Ok(String::new());
            }
        }
    }
    let shown: Vec<_> = ranking.hits.iter().take(limit).collect();
    Ok(format(ranking.count, ranking.hits.len(), &shown))
}

/// The best passages of `text` for a free-form `query`, bounded in size, or None when no
/// passage covers at least half of the query words.
pub fn relevant(text: &[u8], query: &str) -> Option<String> {
    // Bound automatic work even if the server allows very large results.
    if text.len() > AUTO_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(text).ok()?;
    let ranking = rank(text, query).ok()?;
    let good: Vec<_> = ranking
        .hits
        .iter()
        .filter(|hit| hit.frequency.iter().filter(|&&n| n > 0).count() * 2 >= ranking.words)
        .collect();
    if good.is_empty() {
        return None;
    }
    let shown: Vec<_> = good.iter().take(2).copied().collect();
    Some(format(ranking.count, good.len(), &shown))
}

// A URL alone gives us no query. Show source lines from across the document
// instead of spending the preview on the first example. Never summarize code.
pub(crate) fn sections(bytes: &[u8]) -> Option<String> {
    const BUDGET: usize = 8192;
    if bytes.len() > AUTO_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut headings = Vec::new();
    let mut fence: Option<&str> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if let Some(marker) = fence {
            if line.starts_with(marker) && line[marker.len()..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if line.starts_with("```") || line.starts_with("~~~") {
            fence = Some(&line[..3]);
            continue;
        }
        let title = line.trim_start_matches('#');
        if (1..=6).contains(&(line.len() - title.len())) && title.starts_with(' ') {
            if headings.len() == 48 || line.len() > 256 {
                return None;
            }
            headings.push((line, Vec::new()));
            continue;
        }
        if let Some((_, lines)) = headings.last_mut()
            && lines.len() < 12
            && (24..=480).contains(&line.len())
            && !raw.starts_with("    ")
            && !line.starts_with(['|', '<', '{', '['])
        {
            lines.push((index + 1, line));
        }
    }
    if headings.len() < 2 || fence.is_some() {
        return None;
    }
    let share = BUDGET / headings.len();
    let mut out = String::new();
    for (title, mut lines) in headings {
        // Prefer concrete settings and limits. Ties keep the original order.
        lines.sort_by_key(|(_, line)| {
            if line.contains('`') {
                0
            } else if line.contains(|c: char| c.is_ascii_digit()) {
                1
            } else {
                2
            }
        });
        let mut section = String::new();
        append_visible(&mut section, title);
        let start = section.len();
        for (number, line) in lines {
            let before = section.len();
            section.push_str(&format!("\n{number}: "));
            append_visible(&mut section, line);
            if section.len() >= share {
                section.truncate(before);
            }
        }
        if section.len() > start {
            out.push_str(&section);
            out.push('\n');
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# One\nintro line\n# Two\nupstream timeout while reading\n# Three\nonly upstream here\n# Four\nthe cache is warm\n";

    #[test]
    fn relevant_keeps_only_passages_covering_the_query() {
        let found = relevant(TEXT.as_bytes(), "upstream timeout gateway").unwrap();
        assert_eq!(
            found,
            "passages=4 matches=1 shown=1\n3-4:# Two upstream timeout while reading"
        );
        assert_eq!(
            relevant(TEXT.as_bytes(), "upstream timeout gateway quota retry"),
            None
        );
        assert_eq!(relevant(TEXT.as_bytes(), "kubernetes"), None);
        assert_eq!(relevant(TEXT.as_bytes(), "  ,; "), None);
        assert_eq!(relevant(&[0xff, 0xfe], "upstream"), None);
    }
}
