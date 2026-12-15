use std::collections::HashMap;

pub const RRF_K: f64 = 60.0;

/// Reciprocal rank fusion over ranked id lists.
pub fn rrf(lists: &[Vec<String>]) -> Vec<(String, f64)> {
    let mut score: HashMap<&str, f64> = HashMap::new();
    for l in lists {
        for (i, id) in l.iter().enumerate() {
            *score.entry(id).or_default() += 1.0 / (RRF_K + i as f64 + 1.0);
        }
    }
    let mut v: Vec<_> = score.into_iter().map(|(k, s)| (k.to_string(), s)).collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

pub const RERANK_WINDOW: usize = 5;
const AGREE_TOP: usize = 1;

/// True when both ranked lists put the same id first: reranking cannot add signal.
pub fn top_agree(dense: &[String], fts: &[String]) -> bool {
    if dense.len() < AGREE_TOP || fts.len() < AGREE_TOP {
        return false;
    }
    let mut a: Vec<&String> = dense[..AGREE_TOP].iter().collect();
    let mut b: Vec<&String> = fts[..AGREE_TOP].iter().collect();
    a.sort();
    b.sort();
    a == b
}

/// BM25 terms of a text: every word split at `_` and camelCase humps, lowercased, plus the
/// joined form of a word with more than one part (`parseHttpRequest` -> `parsehttprequest`,
/// `snake_case` -> `snakecase`), so an exact identifier query matches the identifier itself
/// more strongly than chunks that only share its parts, in either naming style.
pub fn tokenize(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in s
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        let mut parts = Vec::new();
        for seg in word.split('_').filter(|w| !w.is_empty()) {
            let mut cur = String::new();
            let chars: Vec<char> = seg.chars().collect();
            for (i, &c) in chars.iter().enumerate() {
                if i > 0
                    && c.is_uppercase()
                    && (chars[i - 1].is_lowercase()
                        || chars.get(i + 1).is_some_and(|n| n.is_lowercase()))
                {
                    parts.push(std::mem::take(&mut cur).to_lowercase());
                }
                cur.push(c);
            }
            parts.push(cur.to_lowercase());
        }
        parts.retain(|p| !p.is_empty());
        if parts.len() > 1 {
            out.push(parts.concat());
        }
        out.extend(parts);
    }
    out
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut d, mut na, mut nb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        d += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        d / (na.sqrt() * nb.sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rrf_prefers_agreement() {
        let r = rrf(&[
            vec!["a".into(), "b".into(), "c".into()],
            vec!["b".into(), "a".into(), "d".into()],
        ]);
        assert_eq!(r[0].0, "a");
        assert_eq!(r[1].0, "b");
        assert_eq!(r.len(), 4);
    }
    #[test]
    fn tokenizer_splits_identifiers() {
        assert_eq!(
            tokenize("parseHttpRequest"),
            vec!["parsehttprequest", "parse", "http", "request"]
        );
        assert_eq!(tokenize("snake_case"), vec!["snakecase", "snake", "case"]);
        assert_eq!(
            tokenize("parse_httpRequest x"),
            vec!["parsehttprequest", "parse", "http", "request", "x"]
        );
        assert_eq!(tokenize("__init__ a_"), vec!["init", "a"]);
        assert_eq!(tokenize("MAX_LEN"), vec!["maxlen", "max", "len"]);
        // Both naming styles of one identifier share the joined term.
        assert!(tokenize("snakeCase").contains(&"snakecase".to_string()));
    }
    #[test]
    fn rerank_skipped_when_both_lists_agree_on_top_hit() {
        let d: Vec<String> = ["a", "b"].map(String::from).to_vec();
        let f: Vec<String> = ["a", "z"].map(String::from).to_vec();
        assert!(top_agree(&d, &f));
    }
    #[test]
    fn rerank_kept_when_top_hit_differs_or_a_list_is_empty() {
        let d: Vec<String> = ["a", "b"].map(String::from).to_vec();
        let f: Vec<String> = ["b", "a"].map(String::from).to_vec();
        assert!(!top_agree(&d, &f));
        assert!(!top_agree(&d, &[]));
        assert!(!top_agree(&[], &[]));
    }
}
