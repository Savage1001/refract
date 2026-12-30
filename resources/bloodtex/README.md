# BloodTex editor build

The Windows x64 installer ships the official [BloodTex v0.0.9 editor executable](https://github.com/Savage1001/BloodTex/releases/tag/v0.0.9) with its MIT and font license notices. Binary PDF streaming is part of BloodTex starting with this release. Refract checks the executable digest before launching it.

Refract sets `REFRACT_PDF_STDOUT=1` for the compiler child only. In this mode a normal compile writes raw PDF bytes to stdout and diagnostics to stderr. The `-o` argument still names the job for SyncTeX and auxiliary files. Without the environment variable the CLI retains its normal output behavior.

Refract drains both pipes concurrently. It accepts output only on success, saves the download under the project build lock, and hands the same buffer to the viewer. PDFs over 128 MiB use the existing file-backed preview path. The 512 MiB preview cap still applies.

## Updating BloodTex

1. Download `bloodtex-refract.exe`, `OFL.txt` (saved locally as `BloodTex-OFL.txt`), and `SHA256SUMS.txt` from the same official release, and check whether `BloodTex-MIT.txt` needs updating. Verify the executable and font license against the published checksums.
2. Replace the bundled editor executable and update the license notices if needed. Set `BLOODTEX_VERSION` and the expected SHA-256 digest in `native/src/tex.rs`. Update the release link here and the version in `native/README.md`.
3. Run `cargo test --locked --manifest-path native/Cargo.toml --lib -- --test-threads=1 bloodtex draft_preview_compiles_unsaved_overlay_without_touching_saved_files` on Windows x64 (debug mode, which uses `resources/bloodtex`) to check the compiler version, PDF streaming, live draft previews, SyncTeX, and error handling.
