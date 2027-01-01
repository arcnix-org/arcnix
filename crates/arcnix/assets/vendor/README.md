# Bundled desktop assets

These files are embedded into the desktop executable at build time; no CDN,
Node runtime or package manager is required at runtime or for normal Cargo builds.

| Package | Version | Files | License |
| --- | --- | --- | --- |
| `@phosphor-icons/core` | 2.1.1 | Selected `assets/regular` and `assets/fill` SVGs in `phosphor/folder-icons.tsv` | `phosphor/LICENSE` (MIT) |

The embedded Office surface and menu definitions in src/media/office_ui.rs
come from [Syntra office-ui](https://github.com/taidge/syntra/tree/84ac415640cf8bc336dec07f8103e46ec1e5d3e6/crates/office-ui)
under the MIT license in syntra/LICENSE-MIT. Syntra removed this host UI.
Document import and export use the current Syntra Rust crates.
