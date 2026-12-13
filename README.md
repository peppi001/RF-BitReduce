# RF-BitReduce

Streaming RF capture bit-depth reduction for native 16-bit FLAC. Preserves stored sample rate, channel count, sample count and RF tags. Uses the reference FLAC command-line encoder/decoder (bundled where available or installed on PATH).

## Usage

```sh
rf-bitreduce input.flac output.flac --bits 6 --headroom 0.95
```

Two passes: scan full-file peaks, then apply one constant gain and round to the selected number of effective bits, without dither. No resampling. The original file is never overwritten. The output remains 16-bit FLAC with unused low bits zero. Gain and quantizer settings are recorded as tags. Quantization is irreversible. Keep original captures until quality is validated. Existing seek offsets are discarded; STREAMINFO and MD5 are regenerated. Other metadata is copied, including RF sample-rate tags. Requires a filesystem supporting hard links for safe no-overwrite publication. Debian requires the FLAC runtime libraries (install `flac` if missing). Windows and Debian builds are available through Actions artifacts after successful CI.

Build: `cargo build --release`. Test: `cargo test`.
