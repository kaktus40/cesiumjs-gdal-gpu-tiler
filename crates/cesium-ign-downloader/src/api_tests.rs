//! Unit tests for IGN Geoplateforme resolution normalization, facet extraction, and
//! resource classification.

use crate::api::{
    classify_resource, extract_date_from_title, extract_facets_from_title, extract_zone_from_title,
    normalize_resolution,
};

#[test]
fn normalizes_resolutions_and_extracts_facets() {
    assert_eq!(normalize_resolution("0M20"), "20cm");
    assert_eq!(normalize_resolution("0M50"), "50cm");
    assert_eq!(normalize_resolution("5M00"), "5m");
    assert_eq!(normalize_resolution("1M"), "1m");

    let (ch, res, th) =
        extract_facets_from_title("BDORTHO_2-0_RVB-0M50_JP2-E080_LAMB93_D005_2023-01-01");
    assert_eq!(ch.as_deref(), Some("RVB"));
    assert_eq!(res.as_deref(), Some("50cm"));
    assert_eq!(th, None);

    let (_, _, th2) =
        extract_facets_from_title("BDTOPO_3-4_TOUSTHEMES_GPKG_LAMB93_D075_2025-03-15");
    assert_eq!(th2.as_deref(), Some("TOUSTHEMES"));
    assert_eq!(
        extract_zone_from_title("BDORTHO_2-0_RVB-0M50_JP2-E080_LAMB93_D02A_2023-01-01").as_deref(),
        Some("D02A")
    );
    assert_eq!(
        extract_date_from_title("BDTOPO_3-4_TOUSTHEMES_GPKG_LAMB93_D075_2025-03-15").as_deref(),
        Some("2025-03-15")
    );
}

#[test]
fn classifies_official_ign_resources_accurately() {
    assert_eq!(
        classify_resource("BDORTHO", "BD ORTHO", &["JP2-E080".into(), "SHP".into()]),
        "ortho_imagerie"
    );
    assert_eq!(
        classify_resource("RGEALTI", "RGE ALTI", &["ASC".into(), "TIFF".into()]),
        "mnt_altimetrie"
    );
    assert_eq!(
        classify_resource("BDTOPO", "BD TOPO", &["GeoParquet".into(), "GPKG".into()]),
        "vectoriel"
    );
    assert_eq!(
        classify_resource("LIDARHD_NUALID", "Nuages", &["COPC".into()]),
        "lidar_nuages"
    );
    assert_eq!(
        classify_resource("PLANIGN", "Plan IGN", &["TIFF".into()]),
        "cartes_raster"
    );
}
