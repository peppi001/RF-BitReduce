# RF-BitReduce

Streaming RF capture bit-depth reduction for native 16-bit FLAC. The reference libFLAC codec is statically linked into the executable. No external FLAC tool, Python, FFmpeg or additional codec runtime is needed. Debian builds use the standard OS C runtime; Windows builds request static CRT linkage.

## Usage

```sh
rf-bitreduce input.flac output.flac --bits 6 --headroom 0.95
```

Two passes: scan full-file peaks, then apply one constant gain and round to the selected number of effective bits, without dither. No resampling. The original file is never overwritten. The output remains 16-bit FLAC with unused low bits zero. Gain and quantizer settings are recorded as tags. Quantization is irreversible. Keep original captures until quality is validated. Existing seek offsets are discarded; STREAMINFO and MD5 are regenerated. Other metadata is copied, including RF sample-rate tags. Requires a filesystem supporting hard links for safe no-overwrite publication.

FLAC encoding uses level 8. The complete decoded output is independently verified against a BLAKE3 hash of the quantized input PCM. Input and final output are decoded and checked for FLAC errors, MD5 (where present), sample count and output quantization.

Build from source: Rust, Cargo, CMake and a C compiler are needed **only for compilation**. Run `cargo test` and `cargo build --release`. Windows and Debian binaries are available through Actions artifacts after successful CI.

### Building on Windows (MSVC)

```powershell
$env:CMAKE_TOOLCHAIN_FILE = (Resolve-Path cmake/static-crt.cmake).Path
cargo test --release --target x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

The toolchain aligns libFLAC's C runtime with Rust's static CRT. CI rejects external codec and Visual C++ redistributable DLL imports before publishing.

### Progress display

The CLI displays four stages: scanning peaks, quantizing and encoding, finalizing FLAC metadata, and verifying the output. Each known-length stage shows a progress bar, percentage, throughput, elapsed time and estimated remaining time for that stage. Sample throughput is in millions of samples per channel per second; finalization uses MB/s. If the input FLAC does not declare a total sample count, scanning reports the number of processed samples and throughput without guessing an ETA. Interactive terminals update in place; redirected logs receive periodic lines. No additional runtime or build dependency is introduced.

### Multithreaded compression (0.1.5)

Compression level 8 uses the built-in libFLAC multithreaded encoder. By default, the thread count is automatically selected from the logical CPUs available to the process (maximum 64). Set `--threads 20`, `--threads 8`, or `--threads 1` for explicit control. The requested count is checked with libFLAC; unsupported threading causes an error rather than silent single-thread fallback. Quantization, sample rate, metadata, and verification are unchanged. Only FLAC encoding is parallelized; peak scanning and final decoding are not. The encoding progress tracks submitted samples and may pause briefly at the end while worker threads finish.

The build uses a pinned upstream libFLAC development revision for native C11 thread support on MSVC. Before compiling locally, fetch the source:

```sh
git clone https://github.com/xiph/flac.git vendor/flac
git -C vendor/flac checkout 59fa3402cb19b6b7c85b916f138cfb03c7b27504
```

GitHub Actions fetches this exact revision automatically on both platforms. No external executable or codec DLL is required at runtime. CI checks that 1-thread and 4-thread encoding produce identical decoded PCM.

### Encoder performance (0.1.6)

libFLAC's synchronous verify mode is disabled: it decodes each compressed frame on the submitting thread and shifts a potentially large verification FIFO. Instead, the program hashes the exact quantized PCM as it feeds the encoder, then hashes the complete decoded output and rejects any mismatch before publishing. FLAC MD5 verification and sample-count checks remain enabled. Mono input is passed directly from the decoder without per-frame allocation or copying; multichannel interleaving reuses its buffer. A 65,536-entry lookup table reproduces the previous quantizer exactly. Stage 2 now reports input/decode/other time, quantization plus hash time, and encoder call time (including waits). No new runtime dependency or external executable is required.

### Buffered parallel pipeline (0.1.7)

Inspired by the MISRC-GUI recorder: a dedicated producer decodes RF and applies the quantization LUT and PCM hash, while the consumer feeds the multithreaded FLAC encoder in batches of 1,048,576 frames. A bounded eight-batch queue permits overlap without unbounded memory use (32 MiB queued for mono, plus working buffers). Mono uses the planar FLAC API. The existing libFLAC file API already buffers disk output by 10 MiB on Windows. The compression level, default thread policy, quantization and final independent BLAKE3 validation are unchanged. Stage 2 now reports producer and consumer timings, including queue backpressure and waiting for PCM; these timings overlap and should not be summed as elapsed time.

### RAM-to-RAM encoder benchmark (0.1.8)

```sh
rf-bitreduce --benchmark input.flac
rf-bitreduce --benchmark input.flac --samples 100000000 --runs 3 --threads 1,2,4,8,10,16,20
```

Loads and quantizes a representative prefix once (100 million frames per channel by default; about 381 MiB PCM for mono, plus the reserved FLAC buffer). The excerpt's peak-derived gain is used for all runs. The input file is unchanged, and no output files are written. A partial input read checks decoded frames but does not validate the whole source's MD5. The benchmark times only the same level-8 native libFLAC encoding path from RAM to RAM, including worker drain and finalization. Every encoded result is independently decoded in memory and compared sample-for-sample, with FLAC MD5 and STREAMINFO checks, outside the timed interval. CPU time is the native OS process CPU time (all threads), divided by wall time for average logical cores and by available CPU count for utilization. It is not a count of individual active threads. The default thread sweep includes 1,2,4,8,10,16,20 on a 20-logical-CPU system. Every configuration runs three times by default; the median wall-time run and fastest configuration are printed. Explicit thread lists always include a one-thread baseline. Use a longer capture or increase --samples if runs are too short. Input PCM is capped at 2 GiB. Normal conversion is unchanged.

### Parallel decoding and in-place metadata (0.1.9)

```sh
rf-bitreduce input.flac output.flac --threads 8 --decode-threads 8
```

Normal conversion now defaults to at most eight encoder and eight decoder workers. The two counts can be configured independently (encoder 1..64, decoder 1..16). The RAM encoder benchmark retains its full CPU-count sweep. Native FLAC with a known STREAMINFO sample count is decoded in independent sample ranges, with ordered output, frame sequence checks and full original PCM MD5 verification whenever STREAMINFO supplies an MD5. Unknown sample counts, small inputs and `--decode-threads 1` use the original sequential decoder. Each worker buffers at most 32 MiB of decoded PCM; ranges are decoded in bounded waves. Peak scanning, conversion input and final verification use this path. The output metadata region is reserved at encoding and rewritten in place, keeping compressed frame offsets unchanged and avoiding the whole-file copy. The original source is not modified; publication occurs only after the output PCM BLAKE3, sample count and FLAC MD5 checks. Compression level, quantization and 16-bit format are unchanged. CI covers unaligned stereo range seeks, corrupted MD5 rejection, and single/parallel end-to-end equivalence.

### Parallel peak reduction and true video time (0.1.10)

Peak scanning now reduces minimum and maximum on each decoder worker, packs little-endian 16-bit MD5 input on that worker, and combines only extrema and ordered MD5 bytes in the caller. The full original PCM MD5 check remains enabled when present; MD5 digest updates cannot be independently combined across ranges. Peak-only ranges are twice as large as before while keeping the same 32 MiB maximum per worker. No quantization or encoding settings changed. Progress in stages 1, 2 and 4 shows processed video time / total video duration and the throughput relative to real time (e.g. 2.5x). True RF rate comes from RF_SAMPLE_RATE (Hz), then RF_SAMPLE_RATE_KHZ (kHz). The scaled FLAC STREAMINFO audio rate is not interpreted as the real RF rate. For untagged captures specify `--rf-rate 40000000` (or the actual capture rate); otherwise video-time display is omitted. The override affects display only, not the output format or metadata. Stage 3 remains byte-based. Existing wall-time and ETA displays remain. No new dependencies.

### Fused worker pipeline (0.1.11)

Parallel peak scanning checks frame CRCs, sequence and sample counts without computing the redundant full source MD5 or allocating PCM buffers. The full source MD5 is checked during conversion (before publishing) and final output MD5 plus independent BLAKE3 verification are unchanged. Sequential/unknown-length fallback retains native MD5. Decoder workers now quantize directly into owned buffers, pack original PCM for ordered MD5, and validate output quantization during verification. Persistent range workers use ordered zero-capacity handoffs instead of wave barriers; only two owned PCM ranges are queued to the encoder, which still submits million-frame batches. Per active worker up to 48 MiB of PCM plus MD5 input may be used, with at most two extra queued PCM ranges and current consumer/producer buffers. The peak scan allocates no range PCM on the normal parallel conversion path. The full conversion wall time and overall realtime ratio are printed. No new runtime or build dependencies. CI checks exact sequential/parallel PCM, bad MD5 rejection even when the peak pass omits MD5, and rejection of invalid quantization.

### Hardware-scaled workers and contiguous SIMD peak scan (0.1.12)

The automatic conversion encoder and decoder counts split the available logical CPUs (rounded up for the encoder and down for the decoder, minimum one each). Peak scanning defaults to all available logical CPUs. There is no eight-thread ceiling; each pool accepts 1..64 workers, and tiny inputs use fewer workers. Override independently with `--threads N --decode-threads N --scan-threads N`. Concurrent conversion pools can be tuned using the encoder benchmark and real-file timings; CPU count alone does not establish an optimum. Decoder range sizes shrink at high thread counts to bound aggregate PCM and MD5 storage (approximately 384 MiB for active worker buffers, plus queue and other allocations). Peak scanning now divides the input into one contiguous sample range per worker, with only one initial seek/open per worker, no PCM buffer and no ordered range handoff. Runtime-detected AVX2 performs exact signed integer min/max with a portable fallback. Progress is aggregated across workers, so displayed video time represents total processed duration, not a contiguous playback position. Frame CRC, continuity and exact count checks remain; the full input MD5 is checked during conversion and the output MD5/BLAKE3 are unchanged. No new dependencies. Tests compare SIMD and scalar extrema, multiple uneven parallel partitions, and exact PCM verification.

### Verification pipeline and removal of RAM cache (0.1.15)

The compressed-input RAM cache experiment was reverted completely; normal file I/O and OS caching are used on both platforms. Native SIMD and bounded parallel BLAKE3 from 0.1.14 remain. Verification now defaults to available logical CPUs minus the hash pool and one MD5 worker (1..64, override with --verify-threads N). Full ordered MD5 runs in a dedicated thread concurrently with BLAKE3 and parallel FLAC decoding. The bounded two-range MD5 queue limits extra memory. Runtime AVX2 packs mono samples into exact little-endian 16-bit MD5 bytes, with a portable fallback. No checks are omitted: sample count, frame CRCs, sample sequence, quantization mask, full input/output MD5 when present, and canonical BLAKE3 comparison are retained. The final file is published only on success. Verification prints exact wall time, BLAKE3 time and overlapping MD5 compute time. CI tests exact SIMD byte order, hash equivalence, stereo verification and bad MD5/mask rejection. No external runtime dependencies.

### Long RF recordings and 64-bit sample counts (0.1.16)

Native FLAC STREAMINFO stores only 36 bits of total samples (about 28m 38s at 40 MSPS). Some capture tools wrap this field; standard long streams use zero. RF-BitReduce now probes the actual last FLAC frame using the pinned libFLAC API and resolves the full 64-bit length, checking modulo-36 consistency and the RF_TOTAL_SAMPLES tag where needed. A small static libFLAC extension supplies the verified count as an in-memory seek hint, so parallel peak scan, conversion and verification can still operate on long fixed-block native FLAC files. Source bytes are never modified. The complete decode must agree with the recovered count, frame sequence, CRCs and original MD5 when present; final output MD5 and BLAKE3 remain mandatory as before. Oversized output writes zero in STREAMINFO (standard FLAC) and records the exact 64-bit RF_TOTAL_SAMPLES Vorbis tag. Display and ETA use the recovered duration. The encoder, quantizer and thread defaults are unchanged. Tests cover wrap arithmetic and a complete parallel conversion of a real native FLAC fixture with its STREAMINFO count cleared; a full >2^36-sample capture still needs a real-world test.

### Scaled RF STREAMINFO sample counts (0.1.17)

Some RF captures store floor(actual_samples / 1000) in STREAMINFO, in addition to scaling the sample rate. Recognize this only when the last decoded frame confirms the exact integer scaling and RF-rate metadata confirms the 1000x rate ratio (or the full RF_TOTAL_SAMPLES tag independently matches). Unrelated inconsistent lengths are still rejected. The output uses the actual sample count in STREAMINFO when it fits, zero otherwise; incorrect RF_TOTAL_SAMPLES tags are corrected while other metadata is retained. The source is not modified. The new regression fixture has a genuine encoded FLAC stream with a scaled STREAMINFO count and RF tags, and exercises the complete parallel conversion, verification and unchanged source checks.

### Concise console output (0.1.18)

Conversion shows RF rate/duration, four progress stages with ETA and video time, verification success, output size/savings, and total conversion time by default. Use the standalone flag `--verbose` (aliases `-v`, `--debug`) after the input/output paths to show thread counts, recovered length details, peak/gain, compression diagnostics, timing breakdowns and the full BLAKE3 hash. Warnings and errors remain visible in both modes. The explicit benchmark command retains its detailed report. No change to encoding, quantization or integrity checks.

```sh
rf-bitreduce input.flac output.flac --bits 8 --verbose
```
