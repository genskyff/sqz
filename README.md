# sqz

纯 Rust 图片压缩工具，支持 PNG、JPEG、WebP 和 HEIC 输入。默认参数参考 [Squoosh](https://github.com/GoogleChromeLabs/squoosh)。

## 安装

Windows x64 可从 [Releases](../../releases) 下载 zip，解压出 `sqz.exe` 放入 `PATH`，也可用 Cargo 安装。

```shell
cargo install --git https://github.com/genskyff/sqz
```

## 用法

```shell
sqz photo.jpg                            # 默认 q75，输出 photo.min.jpg
sqz IMG_0001.HEIC -s 500KB               # 转成 JPEG，不超过 500KB
sqz *.png *.jpg -q 90 -s 1MB -d out      # 质量不高于 90，且不超过 1MB
sqz photo.jpg -e 1600 -f webp -s 200KB   # WebP，长边 ≤ 1600 px，体积 ≤ 200KB
sqz icon.png -q 100 -o icon.opt.png      # PNG 无损压缩
sqz shot.png --convert-only -f webp      # 转无损 WebP
sqz a.png b.heic -s 300KB --json         # 输出 JSON
```

完整参数见 `sqz --help`。

## JSON 输出

`--json` 输出数组，每个输入一项，省略空字段。

- `status`：`ok`、`kept_original`、`best_effort`、`size_unreachable`、`error`
- `size_unreachable` 时不写文件，`output_bytes` 是能压到的最小值
- `input_width`、`input_height` 为转正后、缩放前的尺寸，`width`、`height` 为输出尺寸
- `tries` 只计搜索采用的试探次数

## 说明

- 默认保留 EXIF、XMP、ICC，同步方向、尺寸和 MWG 区域。JPEG 丢弃超过 64KB 的 EXIF 或 XMP
- HEIC 只取 8-bit 主图，丢弃 HDR 增益图。仅用 nclx 标注的 Display P3 可能偏淡
- 16-bit PNG 降为 8-bit
- 批量处理大图时可用 `-j 4` 限制线程数，降低内存占用
- 退出码：0 成功，1 有文件失败或达不到大小上限，2 参数错误

## 性能分析

```shell
cargo run --release --features hotpath -- assets/sample.heic -e 1600 -d target/profile
```

[hotpath](https://github.com/hotpath-rs/hotpath) 的并行耗时有重叠，总耗时看 `main`。
