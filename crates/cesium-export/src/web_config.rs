//! Web server configuration snippet generators for static Apache (`.htaccess`) and Nginx
//! deployments (`--web-config`).
//!
//! Responsibilities:
//! - Emit CORS, `Content-Encoding: gzip`, MIME type, and immutable cache-control rules for
//!   exported Terrain (`quantized-mesh-1.0`), OGC 3D Tiles 1.1, Imagery (TMS/WMTS/XYZ), and
//!   offline geocoder directories.

use anyhow::Result;
use std::path::Path;

const APACHE_HTACCESS_GZIP: &str = r#"# Static Cesium quantized-mesh-1.0 configuration for Apache (mod_headers + mod_mime)
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.terrain$">
    ForceType application/vnd.quantized-mesh
    <IfModule mod_headers.c>
        Header set Content-Encoding gzip
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>

<Files "layer.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>
"#;

const APACHE_HTACCESS_RAW: &str = r#"# Static Cesium quantized-mesh-1.0 (uncompressed) configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.terrain$">
    ForceType application/vnd.quantized-mesh
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>
"#;

const NGINX_SNIPPET_GZIP: &str = r#"# Include this location block inside your Nginx server { ... } block:
location /terrain/ {
    alias /path/to/your/exported/tiles/;
    add_header Access-Control-Allow-Origin "*" always;
    add_header Access-Control-Allow-Methods "GET, HEAD, OPTIONS" always;
    add_header Access-Control-Allow-Headers "Accept, Origin, Content-Type" always;

    location ~* \.terrain$ {
        default_type application/vnd.quantized-mesh;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location = /terrain/layer.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }
}
"#;

const APACHE_HTACCESS_3DTILES_GZIP: &str = r#"# Static OGC 3D Tiles 1.1 (.glb gzip) configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.glb$">
    ForceType model/gltf-binary
    <IfModule mod_headers.c>
        Header set Content-Encoding gzip
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>

<Files "tileset.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>
"#;

const NGINX_SNIPPET_3DTILES_GZIP: &str = r#"# Include this location block inside your Nginx server { ... } block:
location /tiles3d/ {
    alias /path/to/your/exported/tiles3d/;
    add_header Access-Control-Allow-Origin "*" always;

    location ~* \.glb$ {
        default_type model/gltf-binary;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location = /tiles3d/tileset.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }
}
"#;

/// Return `(.htaccess, nginx_3dtiles.conf, Caddyfile)` snippets for an OGC 3D Tiles 1.1 export.
pub(crate) fn render_3dtiles_web_configs(gunzip: bool) -> [(&'static str, String); 3] {
    let ht = if gunzip {
        APACHE_HTACCESS_3DTILES_GZIP.replace("        Header set Content-Encoding gzip\n", "")
    } else {
        APACHE_HTACCESS_3DTILES_GZIP.to_string()
    };
    let gzip_hdr = if gunzip {
        ""
    } else {
        "\n\t\theader Content-Encoding gzip"
    };
    let caddy = format!(
        ":8085 {{\n\troot * .\n\theader Access-Control-Allow-Origin \"*\"\n\theader Access-Control-Allow-Headers \"Accept, Origin, Content-Type, Range\"\n\t@glb path *.glb *.b3dm *.i3dm *.pnts *.cmpt\n\thandle @glb {{\n\t\theader Content-Type model/gltf-binary{gzip_hdr}\n\t}}\n\tfile_server\n}}\n"
    );
    [
        (".htaccess", ht),
        ("nginx_3dtiles.conf", NGINX_SNIPPET_3DTILES_GZIP.to_string()),
        ("Caddyfile", caddy),
    ]
}

/// Write `.htaccess` and `nginx_3dtiles.conf` into `output_dir` for an OGC 3D Tiles 1.1 export.
///
/// Called by `export_archive` when `--web-config` is enabled.
/// - `output_dir`: destination root directory of the static export.
/// - `gunzip`: when `true`, omits `Content-Encoding: gzip` from the `.glb` Apache rule.
pub(crate) fn write_3dtiles_web_configs(output_dir: &Path, gunzip: bool) -> Result<()> {
    for (name, content) in render_3dtiles_web_configs(gunzip) {
        std::fs::write(output_dir.join(name), content)?;
    }
    Ok(())
}

/// Return `(.htaccess, nginx_imagery.conf, Caddyfile)` snippets for a TMS/WMTS/XYZ imagery export.
pub(crate) fn render_imagery_web_configs(
    service_label: &str,
    tile_ext: &str,
    imagery_mime: &str,
    manifest_name: &str,
) -> [(&'static str, String); 3] {
    let manifest_mime = if manifest_name.ends_with(".json") {
        "application/json"
    } else {
        "application/xml"
    };
    let ht = format!(
        "# Static {service_label} orthoimagery (.{tile_ext}) configuration for Apache\n\
         <IfModule mod_headers.c>\n\
             Header set Access-Control-Allow-Origin \"*\"\n\
             Header set Access-Control-Allow-Methods \"GET, HEAD, OPTIONS\"\n\
             Header set Access-Control-Allow-Headers \"Accept, Origin, Content-Type\"\n\
         </IfModule>\n\n\
         <FilesMatch \"\\.{tile_ext}$\">\n\
             ForceType {imagery_mime}\n\
             <IfModule mod_headers.c>\n\
                 Header set Cache-Control \"public, max-age=31536000, immutable\"\n\
             </IfModule>\n\
         </FilesMatch>\n\n\
         <Files \"{manifest_name}\">\n\
             ForceType {manifest_mime}\n\
             <IfModule mod_headers.c>\n\
                 Header set Cache-Control \"public, max-age=3600\"\n\
             </IfModule>\n\
         </Files>\n"
    );
    let nginx = format!(
        "# Include this location block inside your Nginx server {{ ... }} block:\n\
         location /imagery/ {{\n\
             alias /path/to/your/exported/imagery/;\n\
             add_header Access-Control-Allow-Origin \"*\" always;\n\
             add_header Access-Control-Allow-Headers \"Accept, Origin, Content-Type\" always;\n\n\
             location ~* \\.{tile_ext}$ {{\n\
                 default_type {imagery_mime};\n\
                 add_header Access-Control-Allow-Origin \"*\" always;\n\
                 add_header Cache-Control \"public, max-age=31536000, immutable\" always;\n\
             }}\n\n\
             location = /imagery/{manifest_name} {{\n\
                 default_type {manifest_mime};\n\
                 add_header Access-Control-Allow-Origin \"*\" always;\n\
                 add_header Cache-Control \"public, max-age=3600\" always;\n\
             }}\n\
         }}\n"
    );
    let caddy = format!(
        ":8085 {{\n\troot * .\n\theader Access-Control-Allow-Origin \"*\"\n\t@img path *.{tile_ext}\n\thandle @img {{\n\t\theader Content-Type {imagery_mime}\n\t}}\n\tfile_server\n}}\n"
    );
    [
        (".htaccess", ht),
        ("nginx_imagery.conf", nginx),
        ("Caddyfile", caddy),
    ]
}

/// Write `.htaccess` and `nginx_imagery.conf` into `output_dir` for a TMS/WMTS/XYZ imagery export.
///
/// Called by `export_archive` when `--web-config` is enabled.
/// - `output_dir`: destination root directory of the static export.
/// - `service_label`: human-readable service name (`"TMS"`, `"WMTS"`, or `"XYZ"`).
/// - `tile_ext`: image file extension (`"webp"`, `"jpg"`, or `"png"`).
/// - `imagery_mime`: MIME type of tile payloads (e.g. `"image/webp"`).
/// - `manifest_name`: root manifest filename (`"tilemapresource.xml"`, `"WMTSCapabilities.xml"`,
///   or `"tilejson.json"`).
pub(crate) fn write_imagery_web_configs(
    output_dir: &Path,
    service_label: &str,
    tile_ext: &str,
    imagery_mime: &str,
    manifest_name: &str,
) -> Result<()> {
    for (name, content) in
        render_imagery_web_configs(service_label, tile_ext, imagery_mime, manifest_name)
    {
        std::fs::write(output_dir.join(name), content)?;
    }
    Ok(())
}

/// Return `(.htaccess, nginx_terrain.conf, Caddyfile)` snippets for a quantized-mesh terrain export.
pub(crate) fn render_terrain_web_configs(gunzip: bool) -> [(&'static str, String); 3] {
    let htaccess = if gunzip {
        APACHE_HTACCESS_RAW
    } else {
        APACHE_HTACCESS_GZIP
    };
    let gzip_hdr = if gunzip {
        ""
    } else {
        "\n\t\theader Content-Encoding gzip"
    };
    let caddy = format!(
        ":8085 {{\n\troot * .\n\theader Access-Control-Allow-Origin \"*\"\n\theader Access-Control-Allow-Headers \"Accept, Origin, Content-Type, Range\"\n\t@terrain path *.terrain\n\thandle @terrain {{\n\t\theader Content-Type application/vnd.quantized-mesh{gzip_hdr}\n\t}}\n\tfile_server\n}}\n"
    );
    [
        (".htaccess", htaccess.to_string()),
        ("nginx_terrain.conf", NGINX_SNIPPET_GZIP.to_string()),
        ("Caddyfile", caddy),
    ]
}

/// Write `.htaccess` and `nginx_terrain.conf` into `output_dir` for a quantized-mesh terrain export.
///
/// Called by `export_archive` when `--web-config` is enabled.
pub(crate) fn write_terrain_web_configs(output_dir: &Path, gunzip: bool) -> Result<()> {
    for (name, content) in render_terrain_web_configs(gunzip) {
        std::fs::write(output_dir.join(name), content)?;
    }
    Ok(())
}

/// Write `.htaccess` and `nginx_geocoder.conf` into `output_dir` for an offline geocoder export.
///
/// Called by [`crate::geocoder::export_geocoder`] when `--web-config` is enabled.
pub(crate) fn write_geocoder_web_configs(output_dir: &Path) -> Result<()> {
    let ht = r#"# Static offline geocoder configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<Files "geocoder.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>

<Files "addresses.sqlite">
    ForceType application/vnd.sqlite3
</Files>
"#;
    std::fs::write(output_dir.join(".htaccess"), ht)?;
    let nginx = r#"# Include this location block inside your Nginx server { ... } block:
location /geocoder/ {
    alias /path/to/your/exported/geocoder/;
    add_header Access-Control-Allow-Origin "*" always;

    location = /geocoder/geocoder.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }

    location ~* \.sqlite$ {
        default_type application/vnd.sqlite3;
        add_header Access-Control-Allow-Origin "*" always;
    }
}
"#;
    std::fs::write(output_dir.join("nginx_geocoder.conf"), nginx)?;
    let caddy =
        ":8085 {\n\troot * .\n\theader Access-Control-Allow-Origin \"*\"\n\tfile_server\n}\n";
    std::fs::write(output_dir.join("Caddyfile"), caddy)?;
    Ok(())
}
