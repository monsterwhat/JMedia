//! Pure genre-string resolver and curated genre families.
//!
//! Port of `Utils/GenreNormalizer.java` and `Utils/GenreFamilies.java`.
//! No I/O, no framework imports.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;

pub const UNIDENTIFIED_KEY: &str = "unidentified";
pub const UNIDENTIFIED_NAME: &str = "Unidentified";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Genre {
    pub key: String,
    pub name: String,
}

impl Genre {
    pub fn new(key: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
        }
    }
}

const SENTINELS: &[&str] = &[
    "",
    "unknown",
    "unknown genre",
    "unidentified",
    "unclassified",
    "uncategorized",
    "n a",
    "na",
    "none",
    "no genre",
    "not tagged",
    "other",
    "misc",
    "miscellaneous",
    "various",
    "sconosciuto",
    "sconosciuta",
    "sconosciuti",
    "sconosciute",
    "desconocido",
    "desconocida",
    "desconocidos",
    "sin genero",
    "inconnu",
    "inconnue",
    "unbekannt",
    "onbekend",
    "altro",
    "altra",
    "altri",
    "altre",
    "otro",
    "otra",
    "otros",
    "otras",
    "autre",
    "autres",
    "andere",
    "outro",
    "outra",
    "outros",
    "outras",
    "nieznany",
    "neznan",
    "ei tiedossa",
];

fn aliases() -> &'static HashMap<String, &'static str> {
    static ALIASES: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    ALIASES.get_or_init(|| {
        let mut m = HashMap::new();
        let pairs: &[(&str, &str)] = &[
            ("hip hop", "Hip-Hop"),
            ("hiphop", "Hip-Hop"),
            ("rap", "Hip-Hop"),
            ("r and b", "R&B"),
            ("rnb", "R&B"),
            ("rhythm and blues", "R&B"),
            ("drum and bass", "Drum & Bass"),
            ("drum n bass", "Drum & Bass"),
            ("dnb", "Drum & Bass"),
            ("rock and roll", "Rock & Roll"),
            ("rock n roll", "Rock & Roll"),
            ("edm", "Electronic"),
            ("electronica", "Electronic"),
            ("dance", "Electronic"),
            ("alt rock", "Alternative Rock"),
            ("alternative", "Alternative Rock"),
            ("heavy metal", "Metal"),
            ("kpop", "K-Pop"),
            ("jpop", "J-Pop"),
            ("lofi", "Lo-Fi"),
            ("lo fi", "Lo-Fi"),
            ("synthpop", "Synth-Pop"),
            ("synth pop", "Synth-Pop"),
            ("post rock", "Post-Rock"),
            ("ost", "Soundtrack"),
            ("original soundtrack", "Soundtrack"),
            ("game music", "Video Game Music"),
            ("video game music", "Video Game Music"),
            ("christmas", "Holiday"),
            ("xmas", "Holiday"),
            ("ac dc", "AC/DC"),
            ("acdc", "AC/DC"),
            ("acustico", "Acoustic"),
            ("acustica", "Acoustic"),
            ("gospel", "Gospel"),
            ("clasica", "Classical"),
            ("clasico", "Classical"),
            ("musica clasica", "Classical"),
            ("electronico", "Electronic"),
            ("folclor", "Folk"),
            ("folclore", "Folk"),
            ("rock alternativo", "Alternative Rock"),
            ("alternativa", "Alternative Rock"),
            ("alternativo", "Alternative Rock"),
        ];
        for (raw, canonical) in pairs {
            m.insert(key(raw), *canonical);
        }
        m
    })
}

/// Stable matching key for a raw or canonical genre string.
///
/// Mirrors Java: NFKC, `&` -> " and ", `-`/`_` -> space, strip combining marks,
/// lowercase, keep only letters/numbers (separators become spaces), trim.
pub fn key(value: &str) -> String {
    let nfkc: String = value.nfkc().collect();
    let replaced = nfkc.replace('&', " and ").replace(['-', '_'], " ");
    let folded: String = replaced
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    let mut out = String::with_capacity(folded.len());
    for ch in folded.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_combining_mark(c: char) -> bool {
    // Combining Diacritical Marks + extended blocks used by NFD output.
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

fn clean(s: &str) -> String {
    let nfkc: String = s.nfkc().collect();
    let mut out = String::with_capacity(nfkc.len());
    for ch in nfkc.chars() {
        let cp = ch as u32;
        let invisible = matches!(cp, 0x200B..=0x200D | 0xFEFF) || ch.is_control();
        if ch == '\u{00A0}' || invisible {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_sentinel(k: &str) -> bool {
    SENTINELS.contains(&k)
}

fn unidentified() -> Vec<Genre> {
    vec![Genre::new(UNIDENTIFIED_KEY, UNIDENTIFIED_NAME)]
}

fn push_unique(out: &mut Vec<Genre>, keys: &mut HashSet<String>, g: Genre) {
    if g.key.is_empty() || keys.contains(&g.key) {
        return;
    }
    keys.insert(g.key.clone());
    out.push(g);
}

/// Resolve every genre in a raw tag. Never returns an empty list.
pub fn resolve_all(raw: &str) -> Vec<Genre> {
    let cleaned = clean(raw);
    if cleaned.is_empty() {
        return unidentified();
    }
    let whole_key = key(&cleaned);
    if cleaned.is_empty() || is_sentinel(&whole_key) {
        return unidentified();
    }

    // 1. Whole-string alias wins (protects R&B, Drum & Bass, Hip-Hop, AC/DC).
    if let Some(whole_alias) = aliases().get(&whole_key) {
        return vec![Genre::new(key(whole_alias), *whole_alias)];
    }

    // 2. Strip one trailing "(...)" / "[...]" and resolve the inner value.
    let stripped = strip_trailing_group(&cleaned);
    if stripped != cleaned {
        let inner = resolve_all(&stripped);
        if !inner.is_empty() {
            return inner;
        }
    }

    let mut out: Vec<Genre> = Vec::new();
    let mut keys: HashSet<String> = HashSet::new();

    // 3. Explicit list separators.
    let parts = split(&cleaned);
    if parts.len() > 1 {
        for part in &parts {
            if let Some(g) = resolve_single(part) {
                push_unique(&mut out, &mut keys, g);
            }
        }
    }

    // 4. "&" / "and" only when both sides resolve independently and it is not
    //    an abbreviation like R&B / D&B.
    if out.is_empty()
        && let Some(amp) = index_of_and(&cleaned)
        && amp > 0
        && !is_ampersand_abbreviation(&cleaned, amp)
    {
        let left = &cleaned[..amp];
        let sep_len = if cleaned[amp..].to_ascii_lowercase().starts_with(" and ") {
            5
        } else {
            1
        };
        let right = &cleaned[amp + sep_len..];
        if let (Some(l), Some(r)) = (resolve_single(left), resolve_single(right)) {
            push_unique(&mut out, &mut keys, l);
            push_unique(&mut out, &mut keys, r);
        }
    }

    // 5. Single value (unmapped values keep their cleaned display).
    if out.is_empty()
        && let Some(g) = resolve_single(&cleaned)
    {
        push_unique(&mut out, &mut keys, g);
    }

    if out.is_empty() { unidentified() } else { out }
}

/// Primary genre name (first resolved), never empty.
pub fn primary_name(raw: &str) -> String {
    resolve_all(raw)
        .into_iter()
        .next()
        .map(|g| g.name)
        .unwrap_or_else(|| UNIDENTIFIED_NAME.to_string())
}

fn resolve_single(part: &str) -> Option<Genre> {
    let cleaned = clean(part);
    if cleaned.is_empty() {
        return None;
    }
    let k = key(&cleaned);
    if k.is_empty() || is_sentinel(&k) {
        return None;
    }
    if let Some(alias) = aliases().get(&k) {
        return Some(Genre::new(key(alias), *alias));
    }
    Some(Genre::new(k, fix_abbreviations(&title_case(&cleaned))))
}

fn split(value: &str) -> Vec<String> {
    value
        .split(['/', '\\', ',', ';', '|', '·', '•', '+'])
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn index_of_and(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'&' && i > 0 && i < bytes.len() - 1 {
            return Some(i);
        }
        // Compare raw bytes so non-ASCII UTF-8 characters earlier in the string
        // cannot put `i` inside a multi-byte character boundary. A match on the
        // ASCII needle guarantees `i` is itself a valid char boundary.
        if bytes[i..].len() >= 5 && bytes[i..i + 5].eq_ignore_ascii_case(b" and ") {
            return Some(i);
        }
    }
    None
}

fn is_ampersand_abbreviation(value: &str, index: usize) -> bool {
    let chars: Vec<char> = value.chars().collect();
    // Convert byte index to char index (all chars before index are single-byte ASCII
    // in the abbreviated patterns we care about; otherwise bail out conservatively).
    let char_index = match value.char_indices().position(|(b, _)| b == index) {
        Some(i) => i,
        None => return false,
    };
    if char_index == 0 || char_index + 1 >= chars.len() || chars[char_index] != '&' {
        return false;
    }
    let before = chars[char_index - 1];
    let after = chars[char_index + 1];
    if !before.is_alphabetic() || !after.is_alphabetic() {
        return false;
    }
    let before_is_single = char_index < 2 || !chars[char_index - 2].is_alphabetic();
    let after_is_single = char_index + 2 >= chars.len() || !chars[char_index + 2].is_alphabetic();
    before_is_single && after_is_single
}

fn strip_trailing_group(value: &str) -> String {
    let v = value.trim();
    if v.ends_with(')') || v.ends_with(']') {
        let open = if v.ends_with(')') { '(' } else { '[' };
        if let Some(idx) = v.rfind(open)
            && idx > 0
        {
            return v[..idx].trim().to_string();
        }
    }
    value.to_string()
}

fn title_case(value: &str) -> String {
    let mut b = String::new();
    for word in value.to_lowercase().split_whitespace() {
        if word.is_empty() {
            continue;
        }
        if !b.is_empty() {
            b.push(' ');
        }
        for (i, hy) in word.split('-').enumerate() {
            if i > 0 {
                b.push('-');
            }
            if hy.is_empty() {
                continue;
            }
            let mut chars = hy.chars();
            if let Some(first) = chars.next() {
                for uc in first.to_uppercase() {
                    b.push(uc);
                }
                b.push_str(chars.as_str());
            }
        }
    }
    b
}

fn fix_abbreviations(value: &str) -> String {
    // Replace standalone (case-insensitive) r&b / d&b.
    let tokens: Vec<String> = value
        .split(' ')
        .map(|w| match w.to_ascii_lowercase().as_str() {
            "r&b" => "R&B".to_string(),
            "d&b" => "D&B".to_string(),
            _ => w.to_string(),
        })
        .collect();
    tokens.join(" ")
}

// ---------------------------------------------------------------- families

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Family {
    pub key: &'static str,
    pub name: &'static str,
    pub keywords: &'static [&'static str],
    pub explicit_members: &'static [&'static str],
}

/// Curated family table in display order (port of `GenreFamilies.FAMILIES`).
pub const FAMILIES: &[Family] = &[
    Family {
        key: "alternative",
        name: "Alternative",
        keywords: &["alternative"],
        explicit_members: &[
            "alt rock",
            "britpop",
            "shoegaze",
            "grunge",
            "emo",
            "screamo",
            "indie rock",
            "indie pop",
            "madchester",
            "new wave",
            "post punk",
        ],
    },
    Family {
        key: "rock",
        name: "Rock",
        keywords: &[
            "rock",
            "punk",
            "grunge",
            "shoegaze",
            "emo",
            "hardcore",
            "post rock",
            "surf rock",
            "garage rock",
            "psychedelic rock",
            "southern rock",
            "progressive rock",
            "math rock",
        ],
        explicit_members: &[
            "rockabilly",
            "britpop",
            "indie rock",
            "alternative rock",
            "pop rock",
        ],
    },
    Family {
        key: "metal",
        name: "Metal",
        keywords: &[
            "metal",
            "metalcore",
            "deathcore",
            "thrash",
            "doom",
            "djent",
            "grindcore",
            "sludge",
            "stoner",
            "death metal",
            "black metal",
            "power metal",
            "progressive metal",
            "nu metal",
            "symphonic metal",
        ],
        explicit_members: &[],
    },
    Family {
        key: "pop",
        name: "Pop",
        keywords: &[
            "pop",
            "synth pop",
            "dream pop",
            "city pop",
            "k pop",
            "j pop",
            "indie pop",
            "electropop",
            "dance pop",
            "teen pop",
            "power pop",
            "bubblegum",
            "chamber pop",
        ],
        explicit_members: &["synthpop"],
    },
    Family {
        key: "hip-hop",
        name: "Hip-Hop",
        keywords: &[
            "hip hop",
            "rap",
            "trap",
            "drill",
            "boom bap",
            "grime",
            "phonk",
            "trip hop",
            "gangsta rap",
            "conscious hip hop",
        ],
        explicit_members: &["hiphop"],
    },
    Family {
        key: "rnb-soul",
        name: "R&B / Soul",
        keywords: &[
            "r and b",
            "rnb",
            "soul",
            "neo soul",
            "funk",
            "motown",
            "quiet storm",
            "contemporary r and b",
        ],
        explicit_members: &["rhythm and blues"],
    },
    Family {
        key: "electronic",
        name: "Electronic",
        keywords: &[
            "electronic",
            "edm",
            "house",
            "techno",
            "trance",
            "dubstep",
            "drum and bass",
            "dnb",
            "ambient",
            "idm",
            "breakbeat",
            "hardstyle",
            "synthwave",
            "downtempo",
            "chillout",
            "electro",
            "big beat",
            "uk garage",
            "speed garage",
            "future bass",
        ],
        explicit_members: &["electronica"],
    },
    Family {
        key: "jazz",
        name: "Jazz",
        keywords: &[
            "jazz",
            "bebop",
            "swing",
            "fusion",
            "smooth jazz",
            "acid jazz",
            "ragtime",
            "dixieland",
            "cool jazz",
            "hard bop",
            "free jazz",
        ],
        explicit_members: &[],
    },
    Family {
        key: "classical",
        name: "Classical",
        keywords: &[
            "classical",
            "baroque",
            "romantic",
            "opera",
            "orchestral",
            "chamber",
            "piano",
            "symphony",
            "choral",
            "concerto",
        ],
        explicit_members: &["classical crossover"],
    },
    Family {
        key: "folk",
        name: "Folk",
        keywords: &[
            "folk",
            "singer songwriter",
            "americana",
            "celtic",
            "bluegrass",
            "country folk",
            "acoustic",
            "fingerstyle",
        ],
        explicit_members: &[],
    },
    Family {
        key: "country",
        name: "Country",
        keywords: &[
            "country",
            "bluegrass",
            "honky tonk",
            "outlaw country",
            "western",
            "country rock",
            "country pop",
        ],
        explicit_members: &[],
    },
    Family {
        key: "blues",
        name: "Blues",
        keywords: &[
            "blues",
            "delta blues",
            "electric blues",
            "chicago blues",
            "jump blues",
            "piedmont blues",
        ],
        explicit_members: &[],
    },
    Family {
        key: "reggae",
        name: "Reggae",
        keywords: &["reggae", "dancehall", "dub", "ska", "rocksteady", "ragga"],
        explicit_members: &[],
    },
    Family {
        key: "latin",
        name: "Latin",
        keywords: &[
            "latin",
            "salsa",
            "bachata",
            "merengue",
            "cumbia",
            "reggaeton",
            "bossa nova",
            "tango",
            "latin pop",
            "tejano",
            "vallenato",
        ],
        explicit_members: &[],
    },
    Family {
        key: "world",
        name: "World",
        keywords: &[
            "world",
            "afrobeat",
            "afro",
            "flamenco",
            "india",
            "asian",
            "middle eastern",
            "aboriginal",
            "tribal",
            "ethnic",
            "caribbean",
        ],
        explicit_members: &["afro fusion", "afro house"],
    },
    Family {
        key: "gospel",
        name: "Gospel",
        keywords: &["gospel", "christian", "worship", "spiritual", "religious"],
        explicit_members: &["contemporary christian"],
    },
    Family {
        key: "soundtrack",
        name: "Soundtrack",
        keywords: &[
            "soundtrack",
            "score",
            "ost",
            "video game",
            "anime",
            "musical",
            "film",
            "tv theme",
        ],
        explicit_members: &["original soundtrack", "game music"],
    },
    Family {
        key: "holiday",
        name: "Holiday",
        keywords: &["holiday", "christmas", "xmas", "festive", "hanukkah"],
        explicit_members: &[],
    },
    Family {
        key: "new-age",
        name: "New Age",
        keywords: &["new age", "meditation", "relaxation", "healing", "spa"],
        explicit_members: &[],
    },
    Family {
        key: "easy-listening",
        name: "Easy Listening",
        keywords: &[
            "easy listening",
            "lounge",
            "chillout",
            "downtempo",
            "adult contemporary",
            "soft rock",
        ],
        explicit_members: &[],
    },
    Family {
        key: "spoken-word",
        name: "Spoken Word",
        keywords: &[
            "spoken word",
            "audiobook",
            "podcast",
            "comedy",
            "poetry",
            "speech",
        ],
        explicit_members: &[],
    },
    Family {
        key: "children",
        name: "Children's",
        keywords: &["children", "kids", "family", "nursery"],
        explicit_members: &[],
    },
    Family {
        key: "karaoke",
        name: "Karaoke",
        keywords: &["karaoke"],
        explicit_members: &[],
    },
];

pub fn find_family(family_key: &str) -> Option<&'static Family> {
    FAMILIES
        .iter()
        .find(|f| f.key.eq_ignore_ascii_case(family_key))
}

/// All families a canonical genre belongs to (may be empty).
pub fn match_families(genre_key: &str, genre_name: &str) -> Vec<&'static Family> {
    let key = if !genre_key.is_empty() {
        genre_key.to_string()
    } else {
        key(genre_name)
    };
    if key.is_empty() {
        return Vec::new();
    }
    FAMILIES
        .iter()
        .filter(|f| matches_family(f, &key))
        .collect()
}

fn matches_family(family: &Family, genre_key: &str) -> bool {
    for explicit in family.explicit_members {
        let member = key(explicit);
        if !member.is_empty() && genre_key == member {
            return true;
        }
    }
    for keyword in family.keywords {
        let needle = key(keyword);
        if !needle.is_empty() && contains_phrase(genre_key, &needle) {
            return true;
        }
    }
    false
}

/// Whole-phrase match, so "rock" never matches "rocksteady".
pub fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if haystack == needle {
        return true;
    }
    haystack.starts_with(&format!("{needle} "))
        || haystack.ends_with(&format!(" {needle}"))
        || haystack.contains(&format!(" {needle} "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_lists() {
        assert_eq!(resolve_all("R&B"), vec![Genre::new("r and b", "R&B")]);
        assert_eq!(
            resolve_all("hip hop"),
            vec![Genre::new("hip hop", "Hip-Hop")]
        );
        assert_eq!(resolve_all("Rock/Pop").len(), 2);
        assert_eq!(resolve_all("Rock/Pop")[0].name, "Rock");
        assert_eq!(resolve_all("Rock/Pop")[1].name, "Pop");
        assert_eq!(resolve_all("   ")[0].key, UNIDENTIFIED_KEY);
        assert_eq!(resolve_all("Unknown")[0].name, UNIDENTIFIED_NAME);
        let drums = resolve_all("Drum & Bass");
        assert_eq!(drums.len(), 1);
        assert_eq!(drums[0].name, "Drum & Bass");
    }

    #[test]
    fn trailing_group_and_phrase_matching() {
        assert_eq!(resolve_all("Rock (Classic)")[0].name, "Rock");
        assert!(!matches_family(find_family("rock").unwrap(), "rocksteady"));
        assert!(matches_family(
            find_family("rock").unwrap(),
            "alternative rock"
        ));
    }

    #[test]
    fn key_normalization() {
        assert_eq!(key("Hip-Hop"), "hip hop");
        assert_eq!(key("AC/DC"), "ac dc");
        assert_eq!(key("Café"), "cafe");
    }

    #[test]
    fn non_ascii_genre_does_not_panic() {
        assert_eq!(resolve_all("Rock en Español").len(), 1);
        assert_eq!(resolve_all("Rock en Español and Pop").len(), 2);
        assert!(!resolve_all("Música Española & Latina").is_empty());
    }
}
