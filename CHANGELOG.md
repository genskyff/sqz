# Changelog

## [1.7.2](https://github.com/genskyff/sqz/releases/tag/1.7.2) - 2027-01-01

### Changed

- `--help` is down from 97 lines to 32, with one line per option, and `-h` now prints the same text ([451a3fb](https://github.com/genskyff/sqz/commit/451a3fb)).

## [1.7.1](https://github.com/genskyff/sqz/releases/tag/1.7.1) - 2027-01-01

### Fixed

- Animated PNG is now rejected with an error, like animated WebP, instead of silently becoming a still image ([247093e](https://github.com/genskyff/sqz/commit/247093e)).

## [1.7.0](https://github.com/genskyff/sqz/releases/tag/1.7.0) - 2027-01-01

### Changed

- Help, messages and errors are now in English, including the `error` field of `--json`. Scripts that match the Chinese text need an update, while JSON field names, `status` values and exit codes stay the same ([68c8f6d](https://github.com/genskyff/sqz/commit/68c8f6d)).
- Converting JPEG and HEIC to JPEG took 6–27% less time in tests on Windows ([a3abfc7](https://github.com/genskyff/sqz/commit/a3abfc7), [32854e0](https://github.com/genskyff/sqz/commit/32854e0)).
- Lossless PNG output takes about 20% less time for some images when more than 6 threads are available ([61edeb0](https://github.com/genskyff/sqz/commit/61edeb0)).
- Scaling with `-e` and writing JPEG or lossless PNG use less memory in most cases. Peak memory for a batch of 100 JPEG files was 24% lower ([a3abfc7](https://github.com/genskyff/sqz/commit/a3abfc7), [32854e0](https://github.com/genskyff/sqz/commit/32854e0)).
- When several inputs would be written to the same file, the error no longer suggests `--suffix` alone, which could not help, but separate runs with a different `-d` or `--suffix` ([68c8f6d](https://github.com/genskyff/sqz/commit/68c8f6d)).

### Fixed

- `--background` no longer crashes on colors with non-ASCII characters, which are now reported as invalid ([df7a9bb](https://github.com/genskyff/sqz/commit/df7a9bb)).
- XMP orientation, dimensions and MWG regions are now also updated in elements that directly follow text. Before, such elements kept the values of the input ([c79515b](https://github.com/genskyff/sqz/commit/c79515b)).
- JPEG output no longer contains broken XMP when the XMP is 65,503 or 65,504 bytes long. Such XMP is now left out, like anything larger ([82e3217](https://github.com/genskyff/sqz/commit/82e3217)).

## [1.6.0](https://github.com/genskyff/sqz/releases/tag/1.6.0) - 2026-12-24

### Added

- sqz, a command-line image compressor in pure Rust that reads PNG, JPEG, WebP and HEIC and writes PNG, JPEG or WebP, with default settings based on [Squoosh](https://github.com/GoogleChromeLabs/squoosh).
- The output keeps the format of the input, except that HEIC becomes JPEG. `-f` or the extension of the `-o` file selects another format ([fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- `-q` sets the quality from 0 to 100, 75 by default. PNG is reduced to at most 256 colors, or stays lossless with `-q 100`, but 16-bit PNG always becomes 8-bit ([0548ebd](https://github.com/genskyff/sqz/commit/0548ebd), [5fe2478](https://github.com/genskyff/sqz/commit/5fe2478)).
- `-s` finds the highest quality that fits a size limit such as `500KB`, within the bounds set by `--min-quality` and `-q`. If none fits, sqz reports an error and writes nothing, or writes the result at the lowest quality with `--best-effort` ([9cbd643](https://github.com/genskyff/sqz/commit/9cbd643), [fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- `-e` limits the long edge in pixels. Larger images are scaled down, and smaller ones keep their size ([83a2a43](https://github.com/genskyff/sqz/commit/83a2a43)).
- `--convert-only` changes the format with lossless PNG and WebP, or JPEG at quality 100. It needs a format from `-f` or `-o` ([396335a](https://github.com/genskyff/sqz/commit/396335a)).
- EXIF, XMP and ICC are kept by default, and `--strip-all` drops them. Images are turned upright, and orientation, dimensions and MWG regions in the metadata are updated to match. JPEG output leaves out EXIF or XMP over about 64 KiB ([c05f6ec](https://github.com/genskyff/sqz/commit/c05f6ec), [4344b2a](https://github.com/genskyff/sqz/commit/4344b2a), [9a894f7](https://github.com/genskyff/sqz/commit/9a894f7)).
- Results go next to the input with `.min` in the name, such as `photo.min.jpg`. With `-d` they go to that folder, without `.min`. Existing files are only overwritten with `-y` ([fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- When the result is not smaller than an input of the same format, the original is copied instead. This does not apply to scaled images or stripped metadata, and `--allow-larger` turns it off ([fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- Inputs can contain `*` and `?` in every shell, including PowerShell and cmd ([7994b6c](https://github.com/genskyff/sqz/commit/7994b6c)).
- Files are processed in parallel, and `-j` limits the number of threads ([fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- For scripts, `--json` prints a report with one item per input. The exit code is 0 for success, 1 if a file failed or could not meet the size limit, and 2 for invalid arguments. With `--best-effort`, a file above the limit counts as success ([161d3f1](https://github.com/genskyff/sqz/commit/161d3f1), [fb4c23d](https://github.com/genskyff/sqz/commit/fb4c23d)).
- Releases ship `sqz.exe` for Windows x64 in a zip. Installing with `cargo install --git https://github.com/genskyff/sqz` needs Rust 1.101 or newer ([a890a2e](https://github.com/genskyff/sqz/commit/a890a2e), [5f6f2f9](https://github.com/genskyff/sqz/commit/5f6f2f9)).
