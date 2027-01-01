# sqz

A pure Rust image compressor for PNG, JPEG, WebP and HEIC input. Default settings are based on [Squoosh](https://github.com/GoogleChromeLabs/squoosh).

## Install

For Windows x64, download the zip from [Releases](../../releases) and put `sqz.exe` in your `PATH`, or install with Cargo.

```shell
cargo install --git https://github.com/genskyff/sqz
```

## Usage

```shell
sqz photo.jpg                            # q75 by default, writes photo.min.jpg
sqz IMG_0001.HEIC -s 500KB               # convert to JPEG, at most 500KB
sqz *.png *.jpg -q 90 -s 1MB -d out      # at most quality 90, and at most 1MB
sqz photo.jpg -e 1600 -f webp -s 200KB   # WebP, long edge ≤ 1600 px, size ≤ 200KB
sqz icon.png -q 100 -o icon.opt.png      # lossless PNG compression
sqz shot.png --convert-only -f webp      # convert to lossless WebP
sqz a.png b.heic -s 300KB --json         # print JSON
```

See `sqz --help` for all options.

## JSON output

`--json` prints an array with one item per input and leaves out empty fields.

- `status`: `ok`, `kept_original`, `best_effort`, `size_unreachable`, `error`
- For `size_unreachable` no file is written, and `output_bytes` is the smallest size that could be reached
- `input_width` and `input_height` are the upright size before scaling, `width` and `height` are the output size
- `tries` only counts the attempts the search made use of

## Notes

- EXIF, XMP and ICC are kept by default, with orientation, dimensions and MWG regions updated. JPEG drops EXIF or XMP over about 64KiB
- Only the 8-bit primary image of a HEIC is used, without the HDR gain map. Display P3 that is only tagged through nclx may look slightly pale
- 16-bit PNG is reduced to 8-bit
- Animated PNG and WebP are not supported
- For batches of large images, `-j 4` limits the number of threads to lower memory usage
- Exit codes: 0 for success, 1 if a file failed or could not meet the size limit, 2 for invalid arguments

## Profiling

```shell
cargo run --release --features hotpath -- assets/sample.heic -e 1600 -d target/profile
```

Parallel times in [hotpath](https://github.com/hotpath-rs/hotpath) overlap, see `main` for the total.
