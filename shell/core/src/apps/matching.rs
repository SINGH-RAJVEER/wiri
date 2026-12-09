//! Matching a launcher query against app names. Pure, so it is unit-tested.
//!
//! A name matches in one of five tiers, best first:
//!
//! 1. **Exact**: the whole name ("code" → "Code").
//! 2. **Prefix**: the start of the name ("visual" → "Visual Studio Code").
//! 3. **Word prefix**: every query word starts a word of the name, in order
//!    ("studio" → "Visual Studio Code", "vis code" → "Visual Studio Code").
//!    Words split at spaces and punctuation and inside camel case
//!    ("shell" → "PowerShell").
//! 4. **Acronym**: the query starts the name's initials ("vsc" →
//!    "Visual Studio Code", "ps" → "PowerShell").
//! 5. **Subsequence**: the query's letters appear in order ("vscd").
//!
//! Comparison folds case and common Latin accents ("cafe" finds "Café",
//! "strasse" finds "Straße"). Within a tier, the launch history's frecency
//! decides, then how good the match is (an earlier word, a tighter
//! subsequence), then the shorter name, then the name.

use std::cmp::Ordering;

use super::history::History;
use super::App;

/// How a name matched, best last (so `Ord` ranks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Subsequence,
    Acronym,
    WordPrefix,
    Prefix,
    Exact,
}

/// A match: its tier and, within it, how good it is (higher is better).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Score {
    pub tier: Tier,
    pub quality: i32,
}

/// A name prepared for matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The folded name.
    folded: String,
    /// The folded name without spaces or punctuation (for subsequences).
    compact: String,
    /// The folded words.
    words: Vec<String>,
    /// Each word's first character.
    initials: String,
}

impl Key {
    pub fn new(name: &str) -> Self {
        let folded = fold(name);
        let words: Vec<String> = split_words(name).iter().map(|w| fold(w)).collect();
        let initials = words.iter().filter_map(|w| w.chars().next()).collect();
        let compact = folded.chars().filter(|c| c.is_alphanumeric()).collect();
        Key {
            folded,
            compact,
            words,
            initials,
        }
    }
}

/// A query prepared for matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// Folded, trimmed, inner whitespace collapsed to one space.
    text: String,
    tokens: Vec<String>,
    /// Letters and digits only.
    compact: String,
}

impl Query {
    pub fn new(query: &str) -> Self {
        let folded = fold(query);
        let tokens: Vec<String> = folded.split_whitespace().map(str::to_string).collect();
        Query {
            text: tokens.join(" "),
            compact: folded.chars().filter(|c| c.is_alphanumeric()).collect(),
            tokens,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.compact.is_empty()
    }
}

/// How `query` matches `key`; `None` when it does not.
pub fn score(query: &Query, key: &Key) -> Option<Score> {
    if query.is_empty() {
        return None;
    }
    let q = &query.text;
    if key.folded == *q {
        return Some(Score {
            tier: Tier::Exact,
            quality: 0,
        });
    }
    if key.folded.starts_with(q.as_str()) {
        return Some(Score {
            tier: Tier::Prefix,
            quality: 0,
        });
    }
    if let Some(first) = word_prefix(&query.tokens, &key.words) {
        return Some(Score {
            tier: Tier::WordPrefix,
            quality: -(first as i32),
        });
    }
    if query.compact.chars().count() >= 2 && key.initials.starts_with(query.compact.as_str()) {
        return Some(Score {
            tier: Tier::Acronym,
            quality: 0,
        });
    }
    subsequence_span(&query.compact, &key.compact).map(|(start, span)| Score {
        tier: Tier::Subsequence,
        // Tighter first, then earlier.
        quality: -(span as i32 * 64 + start as i32),
    })
}

/// Every token starts a distinct word, in order (greedy, earliest words).
/// Returns the index of the word the first token matched.
fn word_prefix(tokens: &[String], words: &[String]) -> Option<usize> {
    let mut next = 0;
    let mut first = None;
    for token in tokens {
        let at = (next..words.len()).find(|&i| words[i].starts_with(token.as_str()))?;
        first.get_or_insert(at);
        next = at + 1;
    }
    first
}

/// The leftmost-start, then shortest, window of `hay` containing `needle`'s
/// characters in order: `(start, length)` in characters.
fn subsequence_span(needle: &str, hay: &str) -> Option<(usize, usize)> {
    let needle: Vec<char> = needle.chars().collect();
    let hay: Vec<char> = hay.chars().collect();
    if needle.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for start in (0..hay.len()).filter(|&i| hay[i] == needle[0]) {
        let mut n = 1;
        let mut end = start;
        for (i, &c) in hay.iter().enumerate().skip(start + 1) {
            if n == needle.len() {
                break;
            }
            if c == needle[n] {
                n += 1;
                end = i;
            }
        }
        if n < needle.len() {
            break; // No later start can match either.
        }
        let span = end - start + 1;
        if best.is_none_or(|(_, b)| span < b) {
            best = Some((start, span));
        }
    }
    best
}

/// Split a display name into words: at anything that is not a letter or
/// digit, and where a lower-case letter is followed by an upper-case one
/// ("PowerShell" → "Power", "Shell").
pub fn split_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            prev_lower = false;
            continue;
        }
        if prev_lower && c.is_uppercase() && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        word.push(c);
        prev_lower = c.is_lowercase();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Lower case without the common Latin accents. Cheap: one table lookup per
/// non-ASCII character.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        for l in c.to_lowercase() {
            match fold_char(l) {
                Folded::One(f) => out.push(f),
                Folded::Two(a, b) => {
                    out.push(a);
                    out.push(b);
                }
            }
        }
    }
    out
}

enum Folded {
    One(char),
    Two(char, char),
}

fn fold_char(c: char) -> Folded {
    use Folded::*;
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => One('a'),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => One('c'),
        'ď' | 'đ' | 'ð' => One('d'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => One('e'),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => One('g'),
        'ĥ' | 'ħ' => One('h'),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => One('i'),
        'ĵ' => One('j'),
        'ķ' => One('k'),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => One('l'),
        'ñ' | 'ń' | 'ņ' | 'ň' => One('n'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => One('o'),
        'ŕ' | 'ŗ' | 'ř' => One('r'),
        'ś' | 'ŝ' | 'ş' | 'š' => One('s'),
        'ţ' | 'ť' | 'ŧ' => One('t'),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => One('u'),
        'ŵ' => One('w'),
        'ý' | 'ÿ' | 'ŷ' => One('y'),
        'ź' | 'ż' | 'ž' => One('z'),
        'ß' => Two('s', 's'),
        'æ' => Two('a', 'e'),
        'œ' => Two('o', 'e'),
        'þ' => Two('t', 'h'),
        other => One(other),
    }
}

/// The apps with their match keys, built once per enumeration.
#[derive(Debug, Clone, Default)]
pub struct Index {
    pub apps: Vec<App>,
    keys: Vec<Key>,
}

impl Index {
    pub fn new(apps: Vec<App>) -> Self {
        let keys = apps.iter().map(|a| Key::new(&a.name)).collect();
        Index { apps, keys }
    }

    pub fn len(&self) -> usize {
        self.apps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.apps.is_empty()
    }

    /// The best `limit` apps for `query`, best first, as indices into
    /// [`Index::apps`]. An empty query lists the most-used apps (frecency
    /// above zero) instead. `now` is Unix seconds.
    pub fn rank(&self, query: &str, history: &History, now: u64, limit: usize) -> Vec<usize> {
        let query = Query::new(query);
        if query.is_empty() {
            let mut used: Vec<(usize, u32)> = self
                .apps
                .iter()
                .enumerate()
                .map(|(i, a)| (i, history.frecency(&a.id, now)))
                .filter(|&(_, f)| f > 0)
                .collect();
            used.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| self.by_name(a.0, b.0)));
            return used.into_iter().take(limit).map(|(i, _)| i).collect();
        }
        let mut hits: Vec<(usize, Score, u32)> = self
            .keys
            .iter()
            .enumerate()
            .filter_map(|(i, key)| {
                let s = score(&query, key)?;
                Some((i, s, history.frecency(&self.apps[i].id, now)))
            })
            .collect();
        hits.sort_by(|a, b| {
            b.1.tier
                .cmp(&a.1.tier)
                .then(b.2.cmp(&a.2))
                .then(b.1.quality.cmp(&a.1.quality))
                .then_with(|| self.by_name(a.0, b.0))
        });
        hits.into_iter().take(limit).map(|(i, ..)| i).collect()
    }

    /// Shorter names first, then alphabetical.
    fn by_name(&self, a: usize, b: usize) -> Ordering {
        let (a, b) = (&self.keys[a].folded, &self.keys[b].folded);
        a.chars()
            .count()
            .cmp(&b.chars().count())
            .then_with(|| a.cmp(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(query: &str, name: &str) -> Option<Tier> {
        score(&Query::new(query), &Key::new(name)).map(|s| s.tier)
    }

    #[test]
    fn tiers() {
        assert_eq!(s("code", "Code"), Some(Tier::Exact));
        assert_eq!(s("  CODE ", "code"), Some(Tier::Exact));
        assert_eq!(s("visual", "Visual Studio Code"), Some(Tier::Prefix));
        assert_eq!(s("visual studio", "Visual Studio Code"), Some(Tier::Prefix));
        assert_eq!(
            s("visual  studio", "Visual Studio Code"),
            Some(Tier::Prefix)
        );
        assert_eq!(s("studio", "Visual Studio Code"), Some(Tier::WordPrefix));
        assert_eq!(s("vis code", "Visual Studio Code"), Some(Tier::WordPrefix));
        assert_eq!(s("shell", "PowerShell"), Some(Tier::WordPrefix));
        assert_eq!(s("zip", "7-Zip File Manager"), Some(Tier::WordPrefix));
        assert_eq!(s("vsc", "Visual Studio Code"), Some(Tier::Acronym));
        assert_eq!(s("vs", "Visual Studio Code"), Some(Tier::Acronym));
        assert_eq!(s("ps", "PowerShell"), Some(Tier::Acronym));
        assert_eq!(s("wt", "Windows Terminal"), Some(Tier::Acronym));
        assert_eq!(s("vscd", "Visual Studio Code"), Some(Tier::Subsequence));
        assert_eq!(s("calc", "Calculator"), Some(Tier::Prefix));
        assert_eq!(s("ulator", "Calculator"), Some(Tier::Subsequence));
        assert_eq!(s("xyz", "Calculator"), None);
        assert_eq!(s("", "Calculator"), None);
        assert_eq!(s("   ", "Calculator"), None);
        // A single letter is a prefix or a subsequence, never an acronym.
        assert_eq!(s("c", "Visual Studio Code"), Some(Tier::WordPrefix));
    }

    #[test]
    fn word_order_matters_for_word_prefixes() {
        // "code vis": "code" starts word 2, then nothing after it starts with "vis".
        assert_eq!(s("code vis", "Visual Studio Code"), None);
    }

    #[test]
    fn case_and_accents_fold() {
        assert_eq!(s("cafe", "Café Manager"), Some(Tier::Prefix));
        assert_eq!(s("CAFÉ", "cafe"), Some(Tier::Exact));
        assert_eq!(s("strasse", "Straße"), Some(Tier::Exact));
        assert_eq!(s("zurich", "Zürich Maps"), Some(Tier::Prefix));
        assert_eq!(s("lodz", "Łódź"), Some(Tier::Exact));
        assert_eq!(fold("ÆON Œuvre"), "aeon oeuvre");
    }

    #[test]
    fn words_split_at_punctuation_digits_and_camel_case() {
        assert_eq!(
            split_words("PowerShell 7 (x64)"),
            ["Power", "Shell", "7", "x64"]
        );
        assert_eq!(
            split_words("7-Zip File Manager"),
            ["7", "Zip", "File", "Manager"]
        );
        assert_eq!(split_words("OneDrive"), ["One", "Drive"]);
        assert_eq!(split_words("NVIDIA App"), ["NVIDIA", "App"]);
        assert_eq!(split_words("iTunes"), ["i", "Tunes"]);
        assert_eq!(split_words("  "), Vec::<String>::new());
    }

    #[test]
    fn subsequence_prefers_tight_spans() {
        assert_eq!(subsequence_span("ab", "xaxxbab"), Some((5, 2)));
        assert_eq!(subsequence_span("abc", "abxc"), Some((0, 4)));
        assert_eq!(subsequence_span("abc", "acb"), None);
        assert_eq!(subsequence_span("", "abc"), None);
    }

    fn app(name: &str) -> App {
        App {
            name: name.into(),
            id: format!("id:{name}"),
        }
    }

    /// A realistic slice of this machine's Start menu.
    fn machine() -> Index {
        Index::new(
            [
                "Visual Studio Code",
                "Visual Studio Installer",
                "Windows Terminal",
                "Windows PowerShell",
                "Windows PowerShell ISE",
                "PowerShell 7 (x64)",
                "Command Prompt",
                "Calculator",
                "Calendar",
                "Camera",
                "Clock",
                "Code",
                "Control Panel",
                "Character Map",
                "Settings",
                "Snipping Tool",
                "Spotify",
                "Steam",
                "Microsoft Edge",
                "Microsoft Store",
                "Microsoft Teams",
                "Notepad",
                "Notepad++",
                "Paint",
                "File Explorer",
                "Firefox",
                "Task Manager",
                "Terminal",
                "Café Manager",
                "Discord",
                "Docker Desktop",
            ]
            .into_iter()
            .map(app)
            .collect(),
        )
    }

    fn names(index: &Index, query: &str, history: &History) -> Vec<String> {
        index
            .rank(query, history, 1_000_000, 8)
            .into_iter()
            .map(|i| index.apps[i].name.clone())
            .collect()
    }

    #[test]
    fn ranking_on_realistic_names() {
        let idx = machine();
        let none = History::default();
        let top = |q: &str| names(&idx, q, &none).into_iter().next();

        assert_eq!(top("vsc").as_deref(), Some("Visual Studio Code"));
        assert_eq!(top("code").as_deref(), Some("Code"), "exact beats prefix");
        assert_eq!(top("calc").as_deref(), Some("Calculator"));
        assert_eq!(
            top("term").as_deref(),
            Some("Terminal"),
            "prefix beats word prefix"
        );
        assert_eq!(top("wt").as_deref(), Some("Windows Terminal"));
        assert_eq!(
            top("ps").as_deref(),
            Some("PowerShell 7 (x64)"),
            "camel-case acronym"
        );
        assert_eq!(
            top("note").as_deref(),
            Some("Notepad"),
            "shorter first among prefixes"
        );
        assert_eq!(top("cafe").as_deref(), Some("Café Manager"));
        assert_eq!(top("edge").as_deref(), Some("Microsoft Edge"));

        // Prefix tier above word-prefix tier above subsequence.
        let c = names(&idx, "ca", &none);
        assert_eq!(&c[..3], ["Camera", "Calendar", "Calculator"]);
        assert!(c.contains(&"Café Manager".to_string()));
        let shell = names(&idx, "shell", &none);
        assert_eq!(
            &shell[..3],
            [
                "PowerShell 7 (x64)",
                "Windows PowerShell",
                "Windows PowerShell ISE"
            ]
        );

        // Nothing for gibberish.
        assert!(names(&idx, "qqq", &none).is_empty());
        assert!(
            names(&idx, "", &none).is_empty(),
            "no history: nothing for an empty query"
        );
    }

    #[test]
    fn frecency_breaks_ties_within_a_tier_only() {
        let idx = machine();
        let mut h = History::default();
        for _ in 0..5 {
            h.record("id:Calendar", 1_000_000);
        }
        // Both are prefix matches of "cal": the used one first.
        assert_eq!(names(&idx, "cal", &h)[0], "Calendar");
        // But it never lifts a worse tier: "calc" is not a prefix of Calendar.
        assert_eq!(names(&idx, "calc", &h)[0], "Calculator");
        h.record("id:Visual Studio Installer", 1_000_000);
        h.record("id:Visual Studio Installer", 1_000_000);
        assert_eq!(names(&idx, "visual", &h)[0], "Visual Studio Installer");
        assert_eq!(names(&idx, "vsc", &h)[0], "Visual Studio Code");
    }

    #[test]
    fn an_empty_query_lists_the_most_used() {
        let idx = machine();
        let mut h = History::default();
        let now = 1_000_000;
        h.record("id:Spotify", now);
        for _ in 0..3 {
            h.record("id:Terminal", now);
        }
        h.record("id:Uninstalled since", now);
        assert_eq!(names(&idx, "", &h), ["Terminal", "Spotify"]);
        assert_eq!(names(&idx, "  ", &h), ["Terminal", "Spotify"]);
    }

    #[test]
    fn limits() {
        let idx = machine();
        assert_eq!(idx.rank("e", &History::default(), 0, 3).len(), 3);
    }
}
