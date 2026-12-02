# Built-in appearance sources

The built-in color themes come from [VS Code 1.148.0](https://github.com/microsoft/vscode/tree/1.148.0/extensions/theme-defaults/themes).
Run the `theme-importer` binary on `2026-dark.json` and `2026-light.json` inside
that release's `themes` directory. The importer resolves each `include` and
maps the merged workbench colors and TextMate rules. The resulting Dark 2026 and
Light 2026 entries form the `VS Code 2026` family in `vscode.json`.

The file icon association table and font come from the matching
[Seti extension](https://github.com/microsoft/vscode/tree/1.148.0/extensions/theme-seti).
The two palettes share the same font outlines. The Seti table includes VS Code's
file associations and uses Zed's built-in language suffixes to resolve language
IDs such as `rust` and `typescriptreact`.

The workbench SVGs come from the `@vscode/codicons` package at `0.0.46-51`, the
version locked by VS Code 1.148.0. Their names match the corresponding Zed icon
roles. See the bundled `LICENSES` files for attribution.
