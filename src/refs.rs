//! Work out which log entries a SQL query needs, so only those get decoded.
//!
//! The rule is conservative: the selected set must be a superset of every
//! entry the query could read. Anything we cannot reason about loads all.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Default)]
pub struct Refs {
    /// Double-quoted identifiers, e.g. `"/Drive/Pose.translation.x"`.
    idents: Vec<String>,
    /// Single-quoted string literals, e.g. `'/PowerDistribution/Voltage'`.
    literals: Vec<String>,
    /// Query text with quoted parts blanked out, uppercased.
    bare: String,
}

/// What to load from each file.
#[derive(Debug, Clone)]
pub enum Selection {
    All,
    Only(HashSet<String>),
}

impl Selection {
    pub fn wants(&self, name: &str) -> bool {
        match self {
            Selection::All => true,
            Selection::Only(s) => s.contains(name),
        }
    }
}

impl Refs {
    pub fn parse(sql: &str) -> Self {
        let mut r = Refs::default();
        let mut bare = String::with_capacity(sql.len());
        let mut chars = sql.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' || c == '\'' {
                let mut s = String::new();
                loop {
                    match chars.next() {
                        None => break,
                        Some(x) if x == c => {
                            if chars.peek() == Some(&c) {
                                chars.next();
                                s.push(c); // doubled quote = escaped quote
                            } else {
                                break;
                            }
                        }
                        Some(x) => s.push(x),
                    }
                }
                if c == '"' {
                    r.idents.push(s)
                } else {
                    r.literals.push(s)
                }
                bare.push_str(" Q ");
            } else if c == '-' && chars.peek() == Some(&'-') {
                for x in chars.by_ref() {
                    if x == '\n' {
                        break;
                    }
                }
                bare.push(' ');
            } else {
                bare.push(c);
            }
        }
        r.bare = bare.to_ascii_uppercase();
        r
    }

    /// Does the query mention `table` as a bare word (outside quotes)?
    pub fn mentions(&self, table: &str) -> bool {
        let t = table.to_ascii_uppercase();
        self.bare.match_indices(&t).any(|(i, _)| {
            let before = self.bare[..i].chars().next_back();
            let after = self.bare[i + t.len()..].chars().next();
            let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            !word(before) && !word(after)
        })
    }

    /// Does the query read the `text` column of `samples` (or every column)?
    pub fn needs_text(&self) -> bool {
        self.mentions("text") || SELECT_STAR.is_match(&self.bare)
    }

    /// Entries the query needs out of `names` (one file's entry names).
    pub fn select(&self, names: &[&str]) -> Selection {
        if self.is_unsafe() {
            return Selection::All;
        }
        let set: HashSet<&str> = names.iter().copied().collect();
        let mut out: HashSet<String> = HashSet::new();
        for id in &self.idents {
            if let Some(base) = base_entry(id, &set) {
                out.insert(base.to_string());
            }
        }
        for lit in &self.literals {
            if let Some(base) = base_entry(lit, &set) {
                out.insert(base.to_string());
            } else if lit.contains(['%', '_'])
                && let Some(re) = like_regex(lit)
            {
                out.extend(
                    names
                        .iter()
                        .filter(|n| re.is_match(n))
                        .map(|n| n.to_string()),
                );
            }
        }
        if out.is_empty() {
            Selection::All
        } else {
            Selection::Only(out)
        }
    }

    /// Patterns where the literals in the query do not bound the entries read.
    fn is_unsafe(&self) -> bool {
        NAME_NEGATED.is_match(&self.bare)
            || NAME_IN_FUNCTION.is_match(&self.bare)
            || SELECT_STAR.is_match(&self.bare)
    }
}

// `name != ...`, `name NOT LIKE ...`, `NOT name ...`, `name NOT IN (...)`.
static NAME_NEGATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bNAME\s*(!=|<>|NOT\b)|\bNOT\s*\(?\s*(\w+\.)?NAME\b").unwrap());
// Any function applied to `name`, e.g. starts_with(name, ...), lower(name).
static NAME_IN_FUNCTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\w\s*\(\s*(\w+\.)?NAME\b").unwrap());
// `SELECT *`, `, *`, `w.*` — every column requested.
static SELECT_STAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\bSELECT\s+(DISTINCT\s+)?|,\s*|\w\.)\*").unwrap());

/// Exact entry, or the entry a flattened struct column (`entry.field.sub`) belongs to.
fn base_entry<'a>(s: &'a str, names: &HashSet<&str>) -> Option<&'a str> {
    if names.contains(s) {
        return Some(s);
    }
    let mut cut = s;
    while let Some(i) = cut.rfind('.') {
        cut = &cut[..i];
        if names.contains(cut) {
            return Some(cut);
        }
    }
    None
}

/// SQL LIKE pattern -> case-insensitive regex (a superset of LIKE and ILIKE).
fn like_regex(pat: &str) -> Option<Regex> {
    let mut re = String::from("(?is)^");
    for c in pat.chars() {
        match c {
            '%' => re.push_str(".*"),
            '_' => re.push('.'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Regex::new(&re).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: &[&str] = &[
        "/A",
        "/B/Volts",
        "/Pose",
        "/Flywheels/CurrentStatorAmps",
        "/Turret/CurrentStatorAmps",
    ];

    fn sel(sql: &str) -> Option<Vec<String>> {
        match Refs::parse(sql).select(NAMES) {
            Selection::All => None,
            Selection::Only(s) => {
                let mut v: Vec<String> = s.into_iter().collect();
                v.sort();
                Some(v)
            }
        }
    }

    #[test]
    fn literals_and_struct_columns() {
        assert_eq!(
            sel("SELECT max(value) FROM samples WHERE name = '/A'"),
            Some(vec!["/A".into()])
        );
        assert_eq!(
            sel(r#"SELECT "/Pose.translation.x", "/B/Volts" FROM wide"#),
            Some(vec!["/B/Volts".into(), "/Pose".into()])
        );
    }

    #[test]
    fn like_patterns_expand() {
        assert_eq!(
            sel("SELECT name, max(value) FROM samples WHERE name LIKE '%StatorAmps' GROUP BY name"),
            Some(vec![
                "/Flywheels/CurrentStatorAmps".into(),
                "/Turret/CurrentStatorAmps".into()
            ])
        );
    }

    #[test]
    fn unsafe_patterns_load_all() {
        assert_eq!(sel("SELECT name FROM samples WHERE name != '/A'"), None);
        assert_eq!(
            sel("SELECT name FROM samples WHERE name NOT LIKE '/A%'"),
            None
        );
        assert_eq!(
            sel("SELECT * FROM samples WHERE s.name NOT IN ('/A')"),
            None
        );
        assert_eq!(sel("SELECT * FROM wide WHERE \"/A\" > 1"), None);
        assert_eq!(sel("SELECT w.* FROM wide w WHERE \"/A\" > 1"), None);
        assert_eq!(
            sel("SELECT 1 FROM samples WHERE starts_with(name, '/B')"),
            None
        );
        assert_eq!(
            sel("SELECT name, max(value) FROM samples GROUP BY name"),
            None
        );
    }

    #[test]
    fn harmless_not_and_count_star() {
        assert_eq!(
            sel(r#"SELECT count(*) FROM wide WHERE "/A" IS NOT NULL AND NOT "/B/Volts" > 3"#),
            Some(vec!["/A".into(), "/B/Volts".into()])
        );
    }

    #[test]
    fn quotes_and_comments() {
        let r = Refs::parse("SELECT 'it''s' -- wide\nFROM samples");
        assert_eq!(r.literals, ["it's"]);
        assert!(r.mentions("samples"));
        assert!(!r.mentions("wide"));
    }
}
