# Workspace Coding, Documentation & Release Rules (`cesium-gpuTiler`)

Every feature, refactor, or fix **MUST** satisfy all gates below **before** any `git commit`, GitHub push, or `crates.io` publication.

---

## 1. Language Policy (English Only)

- **Strictly English everywhere in the repository**: all Rust source code, inline comments, module headers (`//!`), item `rustdoc` comments (`///`), user/developer guides (`docs/*.md`), diagram labels (`docs/generate_doc_diagrams.py`), all `README.md` files (root and per-crate), shell recipes (`recipes/*`), configuration file comments (`cesium-tiler.toml`), Git commit messages, and this `AGENTS.md` file itself **MUST** be written in clear, idiomatic English.

---

## 2. Code Maintainability & Modularity

- **File size & cohesion**: keep source files focused and readable (target **< 600 lines** per source file). Split any substantial feature into coherent sub-modules organized by responsibility (e.g., `io.rs`, `math.rs`, `georef.rs`, `lod.rs`, `glb.rs`, `spill.rs`, `tests.rs`).
- **Module-level header doc (`//!`)**: every Rust source file must start with a `//!` doc comment explaining its purpose, its role in the pipeline, and its key design decisions.
- **Comprehensive `rustdoc` (`///`)**: every function, struct, enum (public or private), and non-trivial field must have a `///` doc comment specifying intent, inputs/outputs, units (meters, degrees, radians, etc.), and coordinate or encoding invariants.
- **Reuse & deduplication**: avoid duplicating logic; reuse existing helpers and abstractions across the workspace (`cesium-tiler-core`, `cesium-osm`).

---

## 3. Pedagogical Documentation (User & Zero-Prerequisite Developer)

Every new feature, CLI subcommand, or configuration option must update the following documentation in English:

- **User Documentation** (`docs/USER_GUIDE.md`, `docs/CLI_REFERENCE.md`, `docs/DATA_CATALOG.md`):
  - Explain what the feature is for, its trade-offs (size, visual quality, speed), and provide ready-to-copy CLI and Rust API examples.
- **Zero-Prerequisite Developer Documentation** (`docs/DEVELOPER_GUIDE.md`, `docs/ARCHITECTURE.md`):
  - Explain **why** the feature exists and the underlying geospatial / 3D / GPU concepts in plain, accessible words for a developer with no prior domain background (geodesy, ECEF/ENU, quaternions, 3D Tiles LODs, compression, etc.), linking to exact modules.
- **Diagrams & Visuals**:
  - Whenever a new pipeline step or architectural concept is introduced, update `docs/generate_doc_diagrams.py`, regenerate the PNGs in `docs/images/`, visually inspect the rendered images, and embed them in the guides.
- **GitHub Pages site & static viewer (keep them evolving in parallel with the tiler)**:
  - `viewer/index.html` (with `viewer/layers.example.json` and `viewer/README.md`) is the **single source** of the static, zero-backend viewer; `recipes/build_pages_demo.sh` copies it to `demo/index.html`, which `.github/workflows/docs.yml` publishes. Never edit `demo/index.html` by hand.
  - Whenever a new layer type, rendering option, or output format is added to the tiler, add matching support to `viewer/index.html` (and mirror it in `crates/cesium-viewer/src/viewer.html` when it applies), regenerate the demo with `recipes/build_pages_demo.sh`, and update the landing page `docs/site/index.html` (features, gallery, quickstart).
---

## 4. Systematic README & Prerequisites Pass

- Review and update the **root `README.md`** (feature summary, CLI examples, complete `cesium-tiler.toml` / CLI parameter reference table, links to guides and recipes).
- **Verify and update prerequisites**: whenever a feature, flag, or recipe introduces or changes any library or external CLI dependency, update **runtime, build, and optional external/recipe prerequisites** in both the root `README.md` (`## Prerequisites & System Dependencies` and `### Optional External Tools`) and **`recipes/README.md`** (`## Prerequisites`).
- Update **`recipes/README.md`** for every newly added or modified recipe.
- Before any `crates.io` release, review and update per-crate `README.md` files and crate descriptions as needed.

---

## 5. Executable Recipes & "With vs Without" Comparisons

- Every new feature must ship with an **end-to-end runnable recipe** in `recipes/` (using either a small zero-download synthetic dataset or a lightweight cached public sample).
- Whenever a feature introduces **comparable modes or options** (compression codecs, texture formats, LOD refinement strategies, SH degrees, etc.), add a **side-by-side comparison recipe ("with vs without")** printing measured differences (archive size, tile count, attributes).
- Run all added or affected recipes and confirm they succeed cleanly before committing.

---

## 6. Mandatory Quality Gate Before Commit / GitHub Push / `crates.io` Release

Run and verify (0 warnings, 0 failures) before every commit or release:

1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items`
4. `cargo test --workspace -- --test-threads=1`
5. Run all newly added or impacted recipes in `recipes/`.
6. Verify prerequisites in `README.md` (`## Prerequisites & System Dependencies`, `### Optional External Tools`) and `recipes/README.md` (`## Prerequisites`) match all current binary and recipe dependencies.
7. If a layer type or rendering capability changed, confirm `viewer/index.html`, `demo/` (regenerated, loads without console errors) and `docs/site/index.html` are up to date.
8. Check `git status -s`: never commit `docs/roadmaps/`, `input/`, `output/`, `work/`, `.tmp/`, or any temporary file.
9. **Before any `crates.io` publication**:
   - Verify `Cargo.toml` metadata for every crate (`version`, `description`, `license`, `repository`, `readme`, internal dependency version alignment).
   - Run `cargo package --list` and `cargo publish --dry-run` for each target crate.
10. Never run `git push` or `cargo publish` without an explicit request from the user.
