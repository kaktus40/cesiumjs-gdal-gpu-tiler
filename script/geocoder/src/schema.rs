//! Address schema normalization, column alias resolution, batch container, and accent
//! folding for `build-geocoder`.
//!
//! Responsibilities:
//! - Map arbitrary source column names (BAN, IGN BDTOPO, OSM, Cadastre) to canonical
//!   address fields (`ALIASES`, `resolve_fields`).
//! - Assemble normalized `(label, housenumber, street, postcode, city)` rows (`make_row`).
//! - Fold Latin diacritics (`fold_fuzzy`) for FTS5 trigram fuzzy indexing.

use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};

/// Ordered, case-insensitive attribute aliases (first match wins).
pub(crate) const ALIASES: &[(&str, &[&str])] = &[
    (
        "label",
        &[
            "label",
            "full_address",
            "display_name",
            "adresse",
            "address",
            "idu",
            "graphie",
            "nom_toponyme",
            "toponyme",
        ],
    ),
    (
        "housenumber",
        &[
            "numero",
            "housenumber",
            "house_number",
            "addr:housenumber",
            "number",
            "num",
        ],
    ),
    (
        "suffix",
        &[
            "suffixe",
            "rep",
            "repetition",
            "indice_de_repetition",
            "suffix",
            "unit",
        ],
    ),
    (
        "street",
        &[
            "nom_voie",
            "street",
            "addr:street",
            "voie",
            "nom_afnor",
            "road",
            "thoroughfare",
            "toponyme",
            "nom_toponyme",
            "graphie_du_toponyme",
            "graphie",
            "section",
            "name",
            "nom",
            "nature_detaillee",
            "nature",
        ],
    ),
    (
        "locality",
        &[
            "lieu_dit",
            "nom_ld",
            "addr:place",
            "place",
            "hamlet",
            "feuille",
            "nature_detaillee_de_l_objet",
            "nature_de_l_objet",
            "classe_de_l_objet",
        ],
    ),
    (
        "postcode",
        &[
            "code_postal",
            "postcode",
            "postal_code",
            "addr:postcode",
            "zip",
            "zipcode",
            "cp",
            "code_com",
            "insee_com",
        ],
    ),
    (
        "city",
        &[
            "nom_commune",
            "nom_com",
            "city",
            "addr:city",
            "commune",
            "municipality",
            "town",
            "village",
            "locality_name",
        ],
    ),
    ("lon", &["lon", "longitude", "lng", "long", "x"]),
    ("lat", &["lat", "latitude", "y"]),
];

/// Attribute keys (everything except `lon`/`lat`), in [`ALIASES`] order.
pub(crate) const KEYS: [&str; 7] = [
    "label",
    "housenumber",
    "suffix",
    "street",
    "locality",
    "postcode",
    "city",
];

/// Mapping from canonical field key to resolved source column name.
pub(crate) type Fields = HashMap<&'static str, Option<String>>;

/// Normalized output tuple `(label, housenumber, street, postcode, city)`.
pub(crate) type Row = (String, String, String, String, String);

/// One batch of ingested records passed from format readers to the SQLite writer sink.
pub(crate) struct Batch {
    pub(crate) lon: Vec<f64>,
    pub(crate) lat: Vec<f64>,
    pub(crate) cols: Vec<Option<Vec<Option<String>>>>,
    pub(crate) wkb: Option<Vec<Option<Vec<u8>>>>,
    pub(crate) id_adr: Option<Vec<Option<String>>>,
    pub(crate) idu: Option<Vec<Option<String>>>,
}

impl Batch {
    /// Return the number of records in this batch.
    pub(crate) fn len(&self) -> usize {
        self.lon.len()
    }

    /// Borrow the attribute string for canonical column index `k` at row `i`.
    pub(crate) fn get(&self, k: usize, i: usize) -> Option<&str> {
        self.cols[k].as_ref().and_then(|c| c[i].as_deref())
    }
}

/// Print a timestamped progress line to stdout.
pub(crate) fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S"));
}

/// Find the first column name in `names` matching any candidate in `cands` (case-insensitive).
pub(crate) fn find_col(names: &[String], cands: &[&str]) -> Option<String> {
    let lower: HashMap<String, &String> = names.iter().map(|n| (n.to_lowercase(), n)).collect();
    cands
        .iter()
        .find_map(|c| lower.get(*c).map(|s| (*s).clone()))
}

/// Resolve each key in [`ALIASES`] against `names`, honoring explicit `--field` `overrides`.
pub(crate) fn resolve_fields(
    names: &[String],
    overrides: &HashMap<String, String>,
) -> Result<Fields> {
    let lower: HashMap<String, &String> = names.iter().map(|n| (n.to_lowercase(), n)).collect();
    let mut out = Fields::new();
    for (key, cands) in ALIASES {
        if let Some(want) = overrides.get(*key) {
            let Some(col) = lower.get(&want.to_lowercase()) else {
                bail!(
                    "--field {key}={want}: column not found (available: {})",
                    names.join(", ")
                );
            };
            out.insert(key, Some((*col).clone()));
            continue;
        }
        out.insert(
            key,
            cands
                .iter()
                .find_map(|c| lower.get(*c).map(|s| (*s).clone())),
        );
    }
    Ok(out)
}

/// Format resolved field mappings as `"key=col, ..."` for progress logging.
pub(crate) fn mapping_str(f: &Fields) -> String {
    ALIASES
        .iter()
        .filter_map(|(k, _)| f[k].as_ref().map(|v| format!("{k}={v}")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Trim whitespace and convert `"none"` / `"nan"` / `"null"` sentinels to empty strings.
fn clean(v: Option<&str>) -> String {
    let s = v.unwrap_or("").trim();
    match s.to_lowercase().as_str() {
        "none" | "nan" | "null" => String::new(),
        _ => s.to_string(),
    }
}

/// Normalize one raw record (`rec` indexed like [`KEYS`]) into a [`Row`], returning `None` if
/// the resulting `label` is empty.
pub(crate) fn make_row(rec: &[Option<&str>; 7], ignore: &HashSet<String>) -> Option<Row> {
    let mut num = clean(rec[1]);
    if let Some(stem) = num.strip_suffix(".0") {
        if !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit()) {
            num = stem.to_string();
        }
    }
    if ignore.contains(&num) {
        num.clear();
    }
    let suffix = clean(rec[2]);
    let mut street = clean(rec[3]);
    if street.is_empty() {
        street = clean(rec[4]);
    }
    let postcode = clean(rec[5]);
    let city = clean(rec[6]);
    let full_num = if num.is_empty() {
        String::new()
    } else {
        format!("{num} {suffix}").trim().to_string()
    };
    let mut label = clean(rec[0]);
    if label.is_empty() {
        let left = format!("{full_num} {street}").trim().to_string();
        let right = format!("{postcode} {city}").trim().to_string();
        label = [left, right]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
    }
    if label.is_empty() {
        return None;
    }
    Some((label, full_num, street, postcode, city))
}

/// Fold common Latin accents/diacritics to ASCII and lowercase for FTS5 trigram fuzzy search.
pub(crate) fn fold_fuzzy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let folded = match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
            'ď' | 'đ' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
            'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
            'ř' | 'ŕ' => 'r',
            'ś' | 'š' | 'ş' | 'ŝ' => 's',
            'ť' | 'ţ' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' | 'ŷ' => 'y',
            'ž' | 'ź' | 'ż' => 'z',
            'æ' | 'Æ' => 'a',
            'œ' | 'Œ' => 'o',
            c if ('\u{0300}'..='\u{036f}').contains(&c) => continue,
            c => c,
        };
        out.push(folded.to_ascii_lowercase());
    }
    out
}
