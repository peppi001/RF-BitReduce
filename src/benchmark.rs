//! RAM-to-RAM benchmark of the actual libFLAC encoder.
use super::*;

const BATCH: usize = 1_048_576;
const DEFAULT_FRAMES: u64 = 100_000_000;
const MAX_PCM_BYTES: usize = 2 * 1024 * 1024 * 1024;

// Native process CPU time includes the main thread and all libFLAC workers.
#[cfg(target_os = "linux")]
fn cpu_seconds() -> Result<f64> {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9)
}

#[cfg(windows)]
fn cpu_seconds() -> Result<f64> {
    #[repr(C)]
    struct FileTime { low: u32, high: u32 }
    impl FileTime {
        fn ticks(&self) -> u64 { (u64::from(self.high) << 32) | u64::from(self.low) }
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(process: *mut c_void, creation: *mut FileTime,
            exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }
    let mut creation = FileTime { low: 0, high: 0 };
    let mut exit = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok((kernel.ticks() + user.ticks()) as f64 * 1e-7)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn cpu_seconds() -> Result<f64> { Err(fail("CPU-time measurement is supported on Windows and Linux")) }

struct MemorySink<'a> {
    data: &'a mut Vec<u8>,
    pos: usize,
}

unsafe extern "C" fn write_memory(
    _: *const flac::FLAC__StreamEncoder, data: *const u8, bytes: usize,
    _: u32, _: u32, user: *mut c_void,
) -> flac::FLAC__StreamEncoderWriteStatus {
    let sink = &mut *user.cast::<MemorySink<'_>>();
    let Some(end) = sink.pos.checked_add(bytes) else {
        return flac::FLAC__STREAM_ENCODER_WRITE_STATUS_FATAL_ERROR;
    };
    if bytes == 0 { return flac::FLAC__STREAM_ENCODER_WRITE_STATUS_OK; }
    if end > sink.data.len() {
        if sink.data.try_reserve(end - sink.data.len()).is_err() {
            return flac::FLAC__STREAM_ENCODER_WRITE_STATUS_FATAL_ERROR;
        }
        sink.data.resize(end, 0);
    }
    std::ptr::copy_nonoverlapping(data, sink.data.as_mut_ptr().add(sink.pos), bytes);
    sink.pos = end;
    flac::FLAC__STREAM_ENCODER_WRITE_STATUS_OK
}

unsafe extern "C" fn seek_memory(
    _: *const flac::FLAC__StreamEncoder, offset: u64, user: *mut c_void,
) -> flac::FLAC__StreamEncoderSeekStatus {
    let sink = &mut *user.cast::<MemorySink<'_>>();
    if offset > sink.data.len() as u64 {
        return flac::FLAC__STREAM_ENCODER_SEEK_STATUS_ERROR;
    }
    sink.pos = offset as usize;
    flac::FLAC__STREAM_ENCODER_SEEK_STATUS_OK
}

unsafe extern "C" fn tell_memory(
    _: *const flac::FLAC__StreamEncoder, offset: *mut u64, user: *mut c_void,
) -> flac::FLAC__StreamEncoderTellStatus {
    *offset = (*user.cast::<MemorySink<'_>>()).pos as u64;
    flac::FLAC__STREAM_ENCODER_TELL_STATUS_OK
}

struct MemorySource<'a> {
    bytes: &'a [u8],
    pos: usize,
    expected: &'a [i32],
    checked: usize,
    channels: u32,
    failed: bool,
}

unsafe extern "C" fn read_memory(
    _: *const flac::FLAC__StreamDecoder, buffer: *mut u8, bytes: *mut usize, user: *mut c_void,
) -> flac::FLAC__StreamDecoderReadStatus {
    let source = &mut *user.cast::<MemorySource<'_>>();
    let n = (*bytes).min(source.bytes.len() - source.pos);
    *bytes = n;
    if n == 0 { return flac::FLAC__STREAM_DECODER_READ_STATUS_END_OF_STREAM; }
    std::ptr::copy_nonoverlapping(source.bytes.as_ptr().add(source.pos), buffer, n);
    source.pos += n;
    flac::FLAC__STREAM_DECODER_READ_STATUS_CONTINUE
}

unsafe extern "C" fn compare_pcm(
    decoder: *const flac::FLAC__StreamDecoder, _: *const flac::FLAC__Frame,
    planes: *const *const i32, user: *mut c_void,
) -> flac::FLAC__StreamDecoderWriteStatus {
    let source = &mut *user.cast::<MemorySource<'_>>();
    let channels = flac::FLAC__stream_decoder_get_channels(decoder);
    let frames = flac::FLAC__stream_decoder_get_blocksize(decoder) as usize;
    if channels != source.channels || flac::FLAC__stream_decoder_get_bits_per_sample(decoder) != 16
        || frames == 0 || frames > (source.expected.len() - source.checked) / channels as usize {
        source.failed = true;
        return flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT;
    }
    let expected = &source.expected[source.checked..source.checked + frames * channels as usize];
    let matches = if channels == 1 {
        std::slice::from_raw_parts(*planes, frames) == expected
    } else {
        (0..frames).all(|i| (0..channels as usize).all(|c| {
            *(*planes.add(c)).add(i) == expected[i * channels as usize + c]
        }))
    };
    if !matches {
        source.failed = true;
        return flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT;
    }
    source.checked += expected.len();
    flac::FLAC__STREAM_DECODER_WRITE_STATUS_CONTINUE
}

unsafe extern "C" fn memory_decode_error(
    _: *const flac::FLAC__StreamDecoder, _: flac::FLAC__StreamDecoderErrorStatus,
    user: *mut c_void,
) {
    (*user.cast::<MemorySource<'_>>()).failed = true;
}

fn verify_memory(bytes: &[u8], pcm: &[i32], rate: u32, channels: u32) -> Result<()> {
    // Check native STREAMINFO before decoding the entire compressed stream.
    if bytes.len() < 42 || &bytes[..4] != b"fLaC" || bytes[4] & 127 != 0 || bytes[5..8] != [0,0,34] {
        return Err(fail("Invalid benchmark FLAC header"));
    }
    let s = u64::from_be_bytes(bytes[18..26].try_into()?);
    if (s >> 44) as u32 != rate || ((s >> 41) & 7) as u32 + 1 != channels
        || ((s >> 36) & 31) + 1 != 16 || s & 0xfffffffff != pcm.len() as u64 / channels as u64 {
        return Err(fail("Benchmark STREAMINFO mismatch"));
    }
    let mut source = MemorySource { bytes, pos: 0, expected: pcm, checked: 0, channels, failed: false };
    unsafe {
        let decoder = Decoder(flac::FLAC__stream_decoder_new());
        if decoder.0.is_null() { return Err(fail("Could not allocate benchmark decoder")); }
        if flac::FLAC__stream_decoder_set_md5_checking(decoder.0, 1) == 0 {
            return Err(fail("Could not enable benchmark MD5 checking"));
        }
        let status = flac::FLAC__stream_decoder_init_stream(
            decoder.0, Some(read_memory), None, None, None, None,
            Some(compare_pcm), None, Some(memory_decode_error), (&mut source as *mut MemorySource<'_>).cast()
        );
        if status != flac::FLAC__STREAM_DECODER_INIT_STATUS_OK {
            return Err(fail(&format!("Benchmark decoder initialization failed: {status:?}")));
        }
        let ok = flac::FLAC__stream_decoder_process_until_end_of_stream(decoder.0);
        let md5 = flac::FLAC__stream_decoder_finish(decoder.0);
        if ok == 0 || md5 == 0 || source.failed || source.checked != pcm.len() {
            return Err(fail("Benchmark PCM verification failed"));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Measurement {
    threads: u32,
    seconds: f64,
    cpu: f64,
    bytes: usize,
}

fn encode_memory(pcm: &[i32], rate: u32, channels: u32, threads: u32, out: &mut Vec<u8>) -> Result<Measurement> {
    out.clear();
    let mut sink = MemorySink { data: out, pos: 0 };
    let frames = pcm.len() as u64 / channels as u64;
    let mut encoder = Encoder::configured(rate, channels, frames, threads)?;
    unsafe {
        let status = flac::FLAC__stream_encoder_init_stream(
            encoder.0, Some(write_memory), Some(seek_memory), Some(tell_memory),
            None, (&mut sink as *mut MemorySink<'_>).cast()
        );
        if status != flac::FLAC__STREAM_ENCODER_INIT_STATUS_OK {
            return Err(fail(&format!("Benchmark encoder initialization failed: {status:?}")));
        }
    }
    // Time only PCM submission, native compression and final worker drain.
    // Output allocation, input decode, quantization and verification are outside.
    let cpu_start = cpu_seconds()?;
    let wall_start = Instant::now();
    for batch in pcm.chunks(BATCH * channels as usize) {
        encoder.write(batch, (batch.len() / channels as usize) as u32)?;
    }
    encoder.finish()?;
    let seconds = wall_start.elapsed().as_secs_f64();
    let cpu = (cpu_seconds()? - cpu_start).max(0.0);
    Ok(Measurement { threads, seconds, cpu, bytes: sink.data.len() })
}

fn default_threads(available: u32) -> Vec<u32> {
    let max = available.clamp(1,64);
    let mut v: Vec<_> = [1,2,4,8,10,16,20,32,48,64].into_iter().filter(|&n| n <= max).collect();
    if !v.contains(&max) { v.push(max); }
    v
}

fn thread_list(s: &str, available: u32) -> Result<Vec<u32>> {
    if s == "auto" { return Ok(default_threads(available)); }
    let mut v = Vec::new();
    for token in s.split(',') {
        let n: u32 = token.trim().parse()?;
        if !(1..=64).contains(&n) { return Err(fail("Benchmark thread counts must be 1..64")); }
        v.push(n);
    }
    v.sort_unstable();
    v.dedup();
    if v.is_empty() { return Err(fail("Empty benchmark thread list")); }
    if !v.contains(&1) { v.insert(0,1); }
    Ok(v)
}

fn load_pcm(input: &Path, h: &Header, requested: u64, bits: u32, headroom: f64) -> Result<(Vec<i32>, f64)> {
    if h.bits != 16 || h.channels == 0 { return Err(fail("Benchmark requires native 16-bit FLAC")); }
    let frames = if h.samples == 0 { requested } else { requested.min(h.samples) };
    let limit = usize::try_from(frames.checked_mul(h.channels as u64).ok_or_else(||fail("Sample count overflow"))?)?;
    let pcm_bytes = limit.checked_mul(4).ok_or_else(||fail("Memory size overflow"))?;
    if pcm_bytes > MAX_PCM_BYTES {
        return Err(fail("Benchmark PCM exceeds 2 GiB; select a smaller --samples value"));
    }
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(limit).map_err(|_|fail("Could not allocate benchmark PCM"))?;
    let mut progress = Progress::new("Loading benchmark PCM", "S", Some(frames));
    let full = h.samples != 0 && h.samples <= requested;
    let decoded = decode_with_limit(input, h.channels, if full {None} else {Some(frames)}, |block, _| {
        let n = (limit - pcm.len()).min(block.len());
        pcm.extend_from_slice(&block[..n]);
        progress.advance(n as u64 / h.channels as u64);
        Ok(())
    })?;
    if pcm.is_empty() || pcm.len() % h.channels as usize != 0
        || (h.samples != 0 && pcm.len() != limit) || (full && decoded != limit as u64) {
        return Err(fail("Benchmark input sample count mismatch"));
    }
    progress.finish();
    let min = (*pcm.iter().min().unwrap()).min(0) as f64;
    let max = (*pcm.iter().max().unwrap()).max(0) as f64;
    let step = (1i32 << (16-bits)) as f64;
    let positive = ((1i32 << (bits-1))-1) as f64 * step;
    let negative = (1i32 << (bits-1)) as f64 * step;
    let gain = if min == 0.0 && max == 0.0 { 1.0 } else {
        headroom * (if max > 0.0 { positive/max } else { f64::INFINITY })
            .min(if min < 0.0 { negative/(-min) } else { f64::INFINITY })
    };
    let table = quantization_table(gain,bits);
    for x in &mut pcm { *x = table[*x as u16 as usize]; }
    Ok((pcm,gain))
}

pub(super) fn run(mut args: impl Iterator<Item=std::ffi::OsString>) -> Result<()> {
    let input = match args.next() {
        Some(a) if a != "--help" && a != "-h" => PathBuf::from(a),
        _ => {
            println!("Usage: rf-bitreduce --benchmark INPUT.flac [--samples 100000000] [--runs 3] [--threads auto|1,2,4,8,10,16,20] [--bits 6] [--headroom 0.95]");
            return Ok(());
        }
    };
    let available = std::thread::available_parallelism().map(|n|n.get().min(u32::MAX as usize) as u32).unwrap_or(1);
    let mut threads = default_threads(available);
    let mut samples = DEFAULT_FRAMES;
    let mut runs = 3u32;
    let mut bits = 6u32;
    let mut headroom = 0.95f64;
    while let Some(a) = args.next() {
        let v = args.next().ok_or_else(||fail("Missing benchmark option value"))?;
        let v = v.to_str().ok_or_else(||fail("Invalid benchmark option value"))?;
        match a.to_str() {
            Some("--samples") => samples=v.parse()?,
            Some("--runs") => runs=v.parse()?,
            Some("--threads") => threads=thread_list(v,available)?,
            Some("--bits") => bits=v.parse()?,
            Some("--headroom") => headroom=v.parse()?,
            _ => return Err(fail("Unknown benchmark option")),
        }
    }
    if samples == 0 || !(1..=10).contains(&runs) || !(2..=15).contains(&bits)
        || !headroom.is_finite() || headroom <= 0.0 || headroom > 1.0 {
        return Err(fail("Invalid benchmark settings"));
    }
    let h = long_stream::resolved_header(&input,true)?;
    let (pcm,gain) = load_pcm(&input,&h,samples,bits,headroom)?;
    let frames = pcm.len() as u64 / h.channels as u64;
    // Reserve enough for uncompressed 16-bit data plus generous frame overhead.
    let reserve = pcm.len().checked_mul(3).and_then(|n|n.checked_add(65536)).ok_or_else(||fail("Output memory overflow"))?;
    let mut out = Vec::new();
    out.try_reserve_exact(reserve).map_err(|_|fail("Could not allocate benchmark FLAC buffer"))?;
    println!("\nRF-BitReduce {} | RAM-to-RAM FLAC benchmark",env!("CARGO_PKG_VERSION"));
    println!("Frames per channel: {frames}; channels: {}; FLAC header rate: {} Hz",h.channels,h.rate);
    println!("Quantization: {bits} bits; gain: {gain:.9} (benchmark excerpt peaks); compression: 8");
    println!("Logical CPUs available: {available}; runs per configuration: {runs}");
    println!("PCM memory: {:.1} MiB; output capacity: {:.1} MiB",pcm.len() as f64*4.0/1048576.0,out.capacity() as f64/1048576.0);
    if frames < 10_000_000 { println!("Warning: short input; thread startup may dominate. Use a longer RF capture for scaling tests."); }
    if h.samples == 0 || h.samples > frames { println!("Only the selected prefix is loaded; full-file gain and input MD5 are not checked in this mode."); }
    println!("Timed: encoder only; input/output in RAM. Every run is decoded and compared sample-for-sample outside timing.\n");
    let mut results:Vec<Vec<Measurement>>=vec![Vec::new();threads.len()];
    // Alternate sweep direction to reduce systematic warm-up/thermal bias.
    for pass in 0..runs {
        for j in 0..threads.len() {
            let i=if pass%2==0{j}else{threads.len()-1-j};
            let t=threads[i];
            println!("Run {}/{}: {t} thread(s)...",pass+1,runs);
            let m=encode_memory(&pcm,h.rate,h.channels,t,&mut out)?;
            verify_memory(&out,&pcm,h.rate,h.channels)?;
            let cores=m.cpu/m.seconds.max(1e-9);
            println!("  {:.2} MS/s | {:.3}s | CPU {:.2} logical cores ({:.1}% of available) | {:.2} MiB | PCM OK",
                frames as f64/m.seconds.max(1e-9)/1e6,m.seconds,cores,cores/available as f64*100.0,m.bytes as f64/1048576.0);
            results[i].push(m);
        }
    }
    // Use the middle elapsed-time run (upper median if an even run count).
    let mut medians=Vec::new();
    for mut set in results {
        set.sort_by(|a,b|a.seconds.total_cmp(&b.seconds));
        medians.push(set[set.len()/2].clone());
    }
    let baseline=medians[0].seconds;
    println!("\nMedian results (upper median for even run counts):");
    println!("{:>7} {:>10} {:>10} {:>9} {:>10} {:>9} {:>11}","Threads","Seconds","MS/s","Speedup","CPU cores","CPU %","FLAC MiB");
    for m in &medians {
        let secs=m.seconds.max(1e-9);
        let cores=m.cpu/secs;
        println!("{:>7} {:>10.3} {:>10.2} {:>8.2}x {:>10.2} {:>8.1}% {:>11.2}",
            m.threads,m.seconds,frames as f64/secs/1e6,baseline/secs,cores,cores/available as f64*100.0,m.bytes as f64/1048576.0);
    }
    let best=medians.iter().min_by(|a,b|a.seconds.total_cmp(&b.seconds)).unwrap();
    println!("\nFastest: {} thread(s), {:.2} MS/s, {:.2}x vs 1 thread.",best.threads,frames as f64/best.seconds.max(1e-9)/1e6,baseline/best.seconds.max(1e-9));
    println!("All runs passed exact decoded PCM comparison and FLAC MD5 verification. No files written.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ram_encoder_and_verifier() {
        let pcm:Vec<i32>=(0..1_100_123).map(|i|(((i*7919i64)%64) as i32-32)*1024).collect();
        let mut out=Vec::new();
        out.try_reserve_exact(pcm.len()*3+65536).unwrap();
        for t in [1,4] {
            let m=encode_memory(&pcm,40000,1,t,&mut out).unwrap();
            assert!(m.seconds>0.0 && m.cpu>=0.0 && m.bytes>0);
            verify_memory(&out,&pcm,40000,1).unwrap();
            let mut bad=pcm.clone();
            bad[0]+=1024;
            assert!(verify_memory(&out,&bad,40000,1).is_err());
        }
        let stereo:Vec<i32>=pcm[..20000].to_vec();
        encode_memory(&stereo,40000,2,4,&mut out).unwrap();
        verify_memory(&out,&stereo,40000,2).unwrap();
    }
    #[test]
    fn selection_and_baseline() {
        assert_eq!(default_threads(20),vec![1,2,4,8,10,16,20]);
        assert_eq!(thread_list("20,4,4",20).unwrap(),vec![1,4,20]);
        assert!(thread_list("0",20).is_err());
    }
}
