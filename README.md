# RF-BitReduce

A standalone, multithreaded command-line tool for reducing the effective bit depth of RF captures stored as native 16-bit FLAC. Designed for VHS, S-VHS and other RF capture workflows, independent of capture hardware.

**Bit-depth reduction is irreversible.** FLAC compression itself is lossless, but quantization changes the original RF samples. Keep original captures for lossless archival and future restoration.

## Download

Download the ZIP package from the [latest GitHub release](https://github.com/peppi001/RF-BitReduce/releases/latest) ([all releases](https://github.com/peppi001/RF-BitReduce/releases)).

| Platform | Release asset | Executable |
| --- | --- | --- |
| Windows x86-64 | `RF-BitReduce-v*-windows-x86_64.zip` | `rf-bitreduce.exe` |
| Debian 12 x86-64 | `RF-BitReduce-v*-debian12-x86_64.zip` | `rf-bitreduce` |

Each release also includes `SHA256SUMS.txt` for verifying the downloaded ZIP packages.

Extract the ZIP. On Linux, make the binary executable if necessary:

```bash
chmod +x rf-bitreduce
```

libFLAC is statically linked. No external FLAC utility, FFmpeg, Python or separate codec library is required at runtime. Linux uses the standard system runtime libraries.

## Quick start

### Linux

```bash
./rf-bitreduce input.flac output.flac
./rf-bitreduce input.flac output_8bit.flac --bits 8
```

### Windows (PowerShell)

```powershell
.\rf-bitreduce.exe input.flac output.flac
.\rf-bitreduce.exe input.flac output_8bit.flac --bits 8
```

The default is 6 effective bits. Always convert from the original capture, not a previously reduced file. Quote paths containing spaces. The output must not already exist.

## Command-line options

```text
rf-bitreduce INPUT.flac OUTPUT.flac [OPTIONS]
rf-bitreduce --help
```

| Option | Default | Description |
| --- | --- | --- |
| `--bits N` | `6` | Effective bit depth, 2–15. The FLAC container remains 16-bit. |
| `--headroom N` | `0.95` | Target peak headroom factor, greater than 0 and at most 1. |
| `--threads N\|auto` | `auto` | FLAC encoder workers, 1–64. |
| `--decode-threads N\|auto` | `auto` | Input conversion decoder workers, 1–64. |
| `--scan-threads N\|auto` | `auto` | Peak scan decoder workers, 1–64. |
| `--verify-threads N\|auto` | `auto` | Output verification decoder workers, 1–64. |
| `--hash-threads N\|auto` | `auto` | BLAKE3 hash workers, 1–8. |
| `--rf-rate HZ` | RF metadata | True RF sample rate in Hz, used for video-time display only. |
| `--verbose`, `-v`, `--debug` | Off | Show detailed diagnostics and the final BLAKE3 hash. |
| `--help`, `-h` | — | Display command-line help. Use without input/output paths. |

Place conversion options after the input and output paths. Numeric options take a separate value; verbose is a standalone flag. FLAC compression level is fixed at 8.

### Examples

```bash
# Reduce to 7 effective bits.
rf-bitreduce input.flac output_7bit.flac --bits 7

# Show detailed performance and integrity diagnostics.
rf-bitreduce input.flac output_8bit.flac --bits 8 --verbose

# Specify the actual RF rate for an untagged 40 MSPS capture.
rf-bitreduce input.flac output.flac --rf-rate 40000000

# Tune worker counts manually.
rf-bitreduce input.flac output.flac --threads 8 --decode-threads 8 --scan-threads 16 --verify-threads 12 --hash-threads 3
```

On Windows use `.\rf-bitreduce.exe` instead of `rf-bitreduce`; on Linux use `./rf-bitreduce` when the binary is not on PATH.

### Automatic thread selection

Let N be the number of logical CPUs available to the process.

| Stage | Automatic worker count |
| --- | --- |
| Peak scan | N |
| FLAC encoder | N / 2, rounded up |
| Conversion decoder | N / 2, rounded down |
| BLAKE3 | N / 6, rounded down, limited to 1–4 |
| Verification decoder | N minus BLAKE3 workers minus one |

Decoder and encoder counts are limited to 1–64. Small or unknown-length streams may use fewer decoder workers. The best worker counts depend on the CPU, storage and RF signal. The automatic settings are a starting point, not a measured optimum.

## Processing and progress

1. **Scanning peaks:** find the full-file minimum and maximum.
2. **Quantizing and encoding:** apply a constant peak-based gain and round to the selected effective bit depth, without dither, then encode as 16-bit FLAC.
3. **Updating FLAC metadata:** update the reserved metadata region in place.
4. **Verifying output:** independently decode the complete output and compare the quantized PCM with the expected BLAKE3 hash.

The progress display includes throughput, elapsed time, percentage and ETA where the length is known. When the true RF rate is available, sample-based stages also display processed video duration and realtime speed. Parallel progress represents total processed duration, not a contiguous playback position.

The RF rate is read from `RF_SAMPLE_RATE` (Hz), then `RF_SAMPLE_RATE_KHZ` (kHz). Use `--rf-rate` to override the display rate. The FLAC header rate is not assumed to be the true RF rate.

Normal output is concise. Verbose mode adds worker counts, peak and gain values, encoder and verification timings, recovered-length diagnostics and the final hash. Warnings and errors remain visible.

## Format compatibility and integrity

- Native 16-bit FLAC input; mono and multichannel PCM. Other input bit depths and formats are not supported.
- Original sample rate and channel count are retained. No resampling takes place.
- Output is 16-bit FLAC with unused low bits set to zero.
- Long recordings use 64-bit internal sample counts. The program probes the final FLAC frame and recognizes supported RF-specific scaled or wrapped sample counts. Inconsistent lengths are rejected unless the supported recovery rules apply.
- The output STREAMINFO contains the actual sample count when it fits the 36-bit field; otherwise it is zero, with the full count stored in `RF_TOTAL_SAMPLES`. Existing incorrect RF sample-count tags are corrected.
- Original metadata is retained where applicable. STREAMINFO and MD5 are regenerated, obsolete seek offsets are removed, and quantization settings are recorded as tags.
- Input FLAC errors, sample counts and MD5 (where present) are checked. The complete output is checked for quantization, sample count, MD5 (where present) and an independent BLAKE3 match against the intended quantized PCM.
- The original file is not modified. The destination is published only after verification, using a hard link. The destination filesystem must support hard links and have enough free space for the output and temporary processing.
- Normal conversion uses bounded buffers and ordinary file I/O with OS caching; it does not load the entire capture into RAM.

A successful verification confirms the integrity of the **quantized** samples, not equality with the original RF signal.

## Encoder benchmark

The optional RAM-to-RAM benchmark compares FLAC encoder thread counts without writing output files. It loads a prefix of the original RF capture, applies the same quantization algorithm using the excerpt's peak values, and measures encoding speed, CPU utilization and compressed size.

```bash
rf-bitreduce --benchmark input.flac
rf-bitreduce --benchmark input.flac --samples 100000000 --runs 3 --threads 1,2,4,8,10,16,20 --bits 8
```

| Benchmark option | Default | Description |
| --- | --- | --- |
| `--samples N` | `100000000` | Positive number of frames per channel to load. Decoded PCM is capped at 2 GiB. |
| `--runs N` | `3` | Runs per configuration, 1–10. |
| `--threads LIST\|auto` | `auto` | Comma-separated thread counts, 1–64. A one-thread baseline is always included. |
| `--bits N` | `6` | Effective bit depth, 2–15. |
| `--headroom N` | `0.95` | Peak headroom factor, greater than 0 and at most 1. |

Every compressed result is decoded and compared sample-for-sample outside the timed interval. The benchmark reports median timings and the fastest configuration. CPU utilization covers the entire process, including its worker threads. A partial input read does not verify the full source MD5. Benchmark throughput does not represent complete conversion throughput.

## Build from source

Requirements: Rust/Cargo, Git, CMake and a C compiler (MSVC on Windows). These are build-time requirements only.

Fetch the pinned libFLAC source from the repository root:

```bash
git clone https://github.com/xiph/flac.git vendor/flac
git -C vendor/flac checkout 59fa3402cb19b6b7c85b916f138cfb03c7b27504
```

The build script adds the required in-memory 64-bit seek hint to the vendored decoder. GitHub Actions fetches the pinned source automatically.

### Debian 12

```bash
cargo test --release
cargo build --release
```

Binary: `target/release/rf-bitreduce`.

### Windows (MSVC)

```powershell
$env:CMAKE_TOOLCHAIN_FILE = (Resolve-Path cmake/static-crt.cmake).Path
cargo test --release --target x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

Binary: `target/x86_64-pc-windows-msvc/release/rf-bitreduce.exe`.

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party components and licensing information.
