use std::{env, fs::{self, File}, io::{self, Read, Write, BufReader, BufWriter}, path::{Path, PathBuf}, ffi::{CString, c_void}};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn fail(s: &str) -> Box<dyn std::error::Error> { io::Error::new(io::ErrorKind::Other,s).into() }


use std::io::IsTerminal;
use std::time::{Duration, Instant};

struct Progress {
    label: &'static str,
    unit: &'static str,
    total: Option<u64>,
    done: u64,
    started: Instant,
    last: Instant,
    terminal: bool,
    active: bool,
    rf_rate: Option<f64>,
}

fn clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 { return "--:--:--".into(); }
    let s = seconds.ceil() as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

fn video_clock(seconds:f64)->String {
    if !seconds.is_finite()||seconds<0.0{return "--:--:--.---".into()}
    let ms=(seconds*1000.0).floor() as u64;
    format!("{:02}:{:02}:{:02}.{:03}",ms/3_600_000,(ms/60_000)%60,(ms/1000)%60,ms%1000)
}

// RF capture tools often store a deliberately scaled FLAC header rate.
// Only explicit RF tags (or the CLI override) establish true video time.
fn tagged_rf_rate(h:&Header)->Option<f64>{
    let mut hz=None;
    let mut khz=None;
    for (_,data) in h.metadata.iter().filter(|(kind,_)|*kind==4) {
        let mut p=0usize;
        fn number(data:&[u8],p:&mut usize)->Option<usize>{
            let end=p.checked_add(4)?;
            let n=u32::from_le_bytes(data.get(*p..end)?.try_into().ok()?) as usize;
            *p=end;Some(n)
        }
        let vendor=number(data,&mut p)?;
        p=p.checked_add(vendor)?;
        let count=number(data,&mut p)?;
        for _ in 0..count {
            let n=number(data,&mut p)?;
            let end=p.checked_add(n)?;
            let entry=std::str::from_utf8(data.get(p..end)?).ok();
            p=end;
            if let Some((key,value))=entry.and_then(|s|s.split_once('=')){
                let rate=value.trim().parse::<f64>().ok().filter(|x|x.is_finite()&&*x>0.0);
                if key.eq_ignore_ascii_case("RF_SAMPLE_RATE"){hz=rate;}
                if key.eq_ignore_ascii_case("RF_SAMPLE_RATE_KHZ"){khz=rate.map(|x|x*1000.0).filter(|x|x.is_finite());}
            }
        }
    }
    hz.or(khz)
}

impl Progress {
    fn new(label: &'static str, unit: &'static str, total: Option<u64>) -> Self {
        Self::with_rate(label,unit,total,None)
    }

    fn with_rate(label: &'static str, unit: &'static str, total: Option<u64>, rf_rate:Option<f64>) -> Self {
        let now = Instant::now();
        let mut p = Self {
            label, unit, total: total.filter(|&n| n > 0), done: 0,
            started: now, last: now, terminal: io::stderr().is_terminal(), active: true, rf_rate,
        };
        if p.terminal { let _ = writeln!(io::stderr().lock(), "{}", p.label); }
        p.render(false);
        p
    }

    fn advance(&mut self, n: u64) {
        self.done = self.done.saturating_add(n);
        let interval = if self.terminal { Duration::from_millis(250) } else { Duration::from_secs(5) };
        if self.last.elapsed() >= interval { self.render(false); }
    }

    fn finish(mut self) {
        self.render(true);
        self.active = false;
    }

    fn render(&mut self, finished: bool) {
        self.last = Instant::now();
        let elapsed = self.started.elapsed().as_secs_f64();
        let speed = if elapsed > 0.0 { self.done as f64 / elapsed } else { 0.0 };
        let status = match self.total {
            Some(total) => {
                let fraction = (self.done as f64 / total as f64).clamp(0.0, 1.0);
                let filled = (fraction * 16.0).floor() as usize;
                let eta = if finished { 0.0 } else if speed > 0.0 {
                    total.saturating_sub(self.done) as f64 / speed
                } else { f64::NAN };
                format!("[{}{}] {:6.2}%  ETA {}", "#".repeat(filled), "-".repeat(16-filled), fraction*100.0, clock(eta))
            }
            None => format!("{} processed  ETA --:--:--", self.done),
        };
        let label = if self.terminal { "" } else { self.label };
        let video=match self.rf_rate {
            Some(rate)=>{
                let total=self.total.map(|n|video_clock(n as f64/rate)).unwrap_or_else(||"--:--:--.---".into());
                format!(" | Video {}/{} | {:.2}x",video_clock(self.done as f64/rate),total,speed/rate)
            }
            None=>String::new(),
        };
        let message = format!("{}{}{} | {:.2} M{}/s{} | {}{}", label, if label.is_empty() { "" } else { " " }, status, speed/1_000_000.0, self.unit, video, clock(elapsed), if finished { " | done" } else { "" });
        let mut out = io::stderr().lock();
        // Ignore display failures; progress is not part of the output data.
        if self.terminal && !finished {
            let _ = write!(out, "\r{message}");
        } else if self.terminal {
            let _ = writeln!(out, "\r{message}");
        } else {
            let _ = writeln!(out, "{message}");
        }
        let _ = out.flush();
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.active && self.terminal {
            let _ = writeln!(io::stderr().lock());
        }
    }
}

struct Header { rate:u32, channels:u32, bits:u32, samples:u64, metadata:Vec<(u8,Vec<u8>)> }
fn header(path:&Path)->Result<Header>{
    let mut f=BufReader::new(File::open(path)?);
    let mut magic=[0;4]; f.read_exact(&mut magic)?;
    if &magic!=b"fLaC" { return Err(fail("Expected native FLAC")); }
    let mut blocks=Vec::new();
    loop {
        let mut h=[0;4]; f.read_exact(&mut h)?;
        let n=((h[1] as usize)<<16)|((h[2] as usize)<<8)|h[3] as usize;
        let mut data=vec![0;n]; f.read_exact(&mut data)?;
        blocks.push((h[0]&127,data));
        if h[0]&128!=0 {break}
    }
    if blocks.first().map(|b|(b.0,b.1.len()))!=Some((0,34)){return Err(fail("Invalid STREAMINFO"))}
    let s=u64::from_be_bytes(blocks[0].1[10..18].try_into()?);
    Ok(Header{rate:(s>>44) as u32,channels:((s>>41)&7) as u32+1,bits:((s>>36)&31) as u32+1,samples:s&0xfffffffff,metadata:blocks})
}
use libflac_sys as flac;
mod benchmark;
mod parallel;
mod metadata;
mod long_stream;

fn path_cstr(path: &Path) -> Result<CString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }
    #[cfg(not(unix))]
    {
        Ok(CString::new(path.to_str().ok_or_else(||fail("Invalid Unicode path"))?)?)
    }
}

struct Decoder(*mut flac::FLAC__StreamDecoder);
impl Drop for Decoder {
    fn drop(&mut self) { if !self.0.is_null() { unsafe { flac::FLAC__stream_decoder_delete(self.0); } } }
}
struct DecodeContext<F> {
    callback: F,
    count: u64,
    error: Option<String>,
    channels: u32,
    interleaved: Vec<i32>,
}
unsafe extern "C" fn decoder_write<F: FnMut(&[i32], u32) -> Result<()>>(
    decoder: *const flac::FLAC__StreamDecoder,
    frame: *const flac::FLAC__Frame,
    buffer: *const *const i32,
    data: *mut c_void,
) -> flac::FLAC__StreamDecoderWriteStatus {
    let ctx = &mut *(data as *mut DecodeContext<F>);
    let channels = flac::FLAC__stream_decoder_get_channels(decoder);
    let bits = flac::FLAC__stream_decoder_get_bits_per_sample(decoder);
    let frames = flac::FLAC__stream_decoder_get_blocksize(decoder);
    if channels != ctx.channels || bits != 16 || frames == 0
        || (*frame).header.number_type!=flac::FLAC__FRAME_NUMBER_TYPE_SAMPLE_NUMBER
        || (*frame).header.number.sample_number!=ctx.count/u64::from(ctx.channels) {
        ctx.error = Some("Unexpected FLAC frame format".into());
        return flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let planes = std::slice::from_raw_parts(buffer, channels as usize);
        // Mono RF is already contiguous: do not allocate or copy each FLAC frame.
        if channels == 1 {
            let pcm = std::slice::from_raw_parts(planes[0], frames as usize);
            (ctx.callback)(pcm, frames)?;
        } else {
            ctx.interleaved.clear();
            ctx.interleaved.reserve(frames as usize * channels as usize);
            for i in 0..frames as usize {
                for &plane in planes { ctx.interleaved.push(*plane.add(i)); }
            }
            (ctx.callback)(&ctx.interleaved, frames)?;
        }
        ctx.count += frames as u64 * channels as u64;
        Ok::<(), Box<dyn std::error::Error>>(())
    }));
    match result {
        Ok(Ok(())) => flac::FLAC__STREAM_DECODER_WRITE_STATUS_CONTINUE,
        Ok(Err(e)) => { ctx.error=Some(e.to_string()); flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT }
        Err(_) => { ctx.error=Some("Decoder callback panicked".into()); flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT }
    }
}
unsafe extern "C" fn decoder_error<F>(
    _decoder: *const flac::FLAC__StreamDecoder,
    status: flac::FLAC__StreamDecoderErrorStatus,
    data: *mut c_void,
) {
    let ctx = &mut *(data as *mut DecodeContext<F>);
    ctx.error = Some(format!("FLAC decoder error: {status:?}"));
}
fn decode<F: FnMut(&[i32], u32) -> Result<()>>(input: &Path, channels:u32, callback:F) -> Result<u64> {
    decode_with_limit(input,channels,None,callback)
}
fn decode_with_limit<F: FnMut(&[i32], u32) -> Result<()>>(input: &Path, channels:u32, limit:Option<u64>, callback:F) -> Result<u64> {
    let name = path_cstr(input)?;
    let mut ctx = DecodeContext { callback, count:0, error:None, channels, interleaved:Vec::new() };
    unsafe {
        let decoder=Decoder(flac::FLAC__stream_decoder_new());
        if decoder.0.is_null() { return Err(fail("Could not allocate FLAC decoder")); }
        if flac::FLAC__stream_decoder_set_md5_checking(decoder.0, if limit.is_some(){0}else{1})==0 {
            return Err(fail("Could not enable FLAC MD5 checking"));
        }
        let status=flac::FLAC__stream_decoder_init_file(decoder.0,name.as_ptr(),Some(decoder_write::<F>),None,Some(decoder_error::<F>),(&mut ctx as *mut DecodeContext<F>).cast());
        if status != flac::FLAC__STREAM_DECODER_INIT_STATUS_OK { return Err(fail(&format!("FLAC decoder initialization failed: {status:?}"))); }
        let ok=if let Some(limit)=limit {
            let mut ok=1;
            while ctx.count/(channels as u64)<limit && flac::FLAC__stream_decoder_get_state(decoder.0)!=flac::FLAC__STREAM_DECODER_END_OF_STREAM {
                ok=flac::FLAC__stream_decoder_process_single(decoder.0);
                if ok==0 || ctx.error.is_some(){break}
            }
            ok
        }else{flac::FLAC__stream_decoder_process_until_end_of_stream(decoder.0)};
        let md5=flac::FLAC__stream_decoder_finish(decoder.0);
        if let Some(error)=ctx.error {return Err(fail(&error));}
        if ok==0 || md5==0 {return Err(fail("FLAC decoding or MD5 verification failed"));}
        Ok(ctx.count)
    }
}
struct Encoder(*mut flac::FLAC__StreamEncoder);
impl Drop for Encoder {
    fn drop(&mut self) { if !self.0.is_null() { unsafe { flac::FLAC__stream_encoder_delete(self.0); } } }
}
impl Encoder {
    fn configured(rate:u32, channels:u32, frames:u64, threads:u32)->Result<Self> {
        unsafe {
            let e=Self(flac::FLAC__stream_encoder_new());
            if e.0.is_null(){return Err(fail("Could not allocate FLAC encoder"))}
            // The final independent PCM hash check replaces synchronous encoder verification.
            // libFLAC's verify mode decodes frames on the submitting thread and moves a FIFO.
            if flac::FLAC__stream_encoder_set_verify(e.0,0)==0
                || flac::FLAC__stream_encoder_set_compression_level(e.0,8)==0
                || flac::FLAC__stream_encoder_set_channels(e.0,channels)==0
                || flac::FLAC__stream_encoder_set_bits_per_sample(e.0,16)==0
                || flac::FLAC__stream_encoder_set_sample_rate(e.0,rate)==0
                || flac::FLAC__stream_encoder_set_total_samples_estimate(e.0,frames)==0 {
                return Err(fail("Invalid FLAC encoder configuration"));
            }
            let thread_status=flac::FLAC__stream_encoder_set_num_threads(e.0,threads);
            if thread_status!=flac::FLAC__STREAM_ENCODER_SET_NUM_THREADS_OK {
                return Err(fail(&format!("Could not enable {threads} FLAC encoder threads (status {thread_status})")));
            }
            if flac::FLAC__stream_encoder_get_num_threads(e.0)!=threads {
                return Err(fail("FLAC encoder thread count mismatch"));
            }
            // Permit valid native FLAC rates outside the streamable subset.
            if flac::FLAC__stream_encoder_set_streamable_subset(e.0,0)==0 {
                return Err(fail("Could not configure FLAC subset"));
            }
            Ok(e)
        }
    }
    fn new(path:&Path, rate:u32, channels:u32, frames:u64, threads:u32)->Result<Self> {
        let name=path_cstr(path)?;
        let e=Self::configured(rate,channels,frames,threads)?;
        unsafe {
            let status=flac::FLAC__stream_encoder_init_file(e.0,name.as_ptr(),None,std::ptr::null_mut());
            if status!=flac::FLAC__STREAM_ENCODER_INIT_STATUS_OK{return Err(fail(&format!("FLAC encoder initialization failed: {status:?}")))}
            Ok(e)
        }
    }
    fn new_padded(path:&Path, rate:u32, channels:u32, frames:u64, threads:u32, padding:&mut metadata::Reservation)->Result<Self> {
        let name=path_cstr(path)?;
        let e=Self::configured(rate,channels,frames,threads)?;
        padding.attach(&e)?;
        unsafe {
            let status=flac::FLAC__stream_encoder_init_file(e.0,name.as_ptr(),None,std::ptr::null_mut());
            if status!=flac::FLAC__STREAM_ENCODER_INIT_STATUS_OK{return Err(fail(&format!("FLAC encoder initialization failed: {status:?}")))}
        }
        Ok(e)
    }
    fn write(&mut self, pcm:&[i32], frames:u32)->Result<()> {
        let ok=unsafe{
            if pcm.len()==frames as usize {
                let plane=[pcm.as_ptr()];
                flac::FLAC__stream_encoder_process(self.0,plane.as_ptr(),frames)
            } else {
                flac::FLAC__stream_encoder_process_interleaved(self.0,pcm.as_ptr(),frames)
            }
        };
        if ok==0 {return Err(fail("FLAC encoding failed"));}
        Ok(())
    }
    fn finish(self)->Result<()> {
        if unsafe{flac::FLAC__stream_encoder_finish(self.0)}==0 {return Err(fail("FLAC encoder finalization or verification failed"))}
        Ok(())
    }
}
fn quantize(x:i16,gain:f64,bits:u32)->i16{
    let step=(1i32<<(16-bits)) as f64;
    let lo=-(1i32<<(bits-1)); let hi=-lo-1;
    (( (x as f64*gain/step).round().clamp(lo as f64,hi as f64) as i32)*(step as i32)) as i16
}
// i32 has no padding; every byte of this initialized slice is valid.
// Native byte order is intentional: both hashes are computed in the same process.
// Chunk boundaries are immaterial to BLAKE3.
#[cfg(test)]
fn hash_pcm(hash: &mut blake3::Hasher, pcm: &[i32]) {
    let bytes = unsafe {
        std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), std::mem::size_of_val(pcm))
    };
    hash.update(bytes);
}

// Use a small dedicated pool, not Rayon's machine-wide default pool.
fn hash_pool(threads:u32)->Result<Option<rayon_core::ThreadPool>>{
    if threads<=1{return Ok(None)}
    Ok(Some(rayon_core::ThreadPoolBuilder::new().num_threads(threads as usize).build()?))
}
fn hash_pcm_fast(hash:&mut blake3::Hasher,pcm:&[i32],pool:Option<&rayon_core::ThreadPool>){
    let bytes=unsafe{std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(),std::mem::size_of_val(pcm))};
    if let Some(pool)=pool.filter(|_|bytes.len()>=1024*1024){
        pool.install(||{hash.update_rayon(bytes);});
    }else{hash.update(bytes);}
}

fn quantization_table(gain:f64,bits:u32)->Vec<i32>{
    (0..=u16::MAX).map(|x|quantize(x as i16,gain,bits) as i32).collect()
}

fn block(w:&mut impl Write,kind:u8,data:&[u8],last:bool)->Result<()>{
    let n=data.len(); if n>0xffffff{return Err(fail("Metadata block too large"))}
    w.write_all(&[kind|if last{128}else{0},(n>>16) as u8,(n>>8) as u8,n as u8])?;
    w.write_all(data)?;Ok(())
}
fn comments(data:Option<&[u8]>,gain:f64,bits:u32)->Result<Vec<u8>>{
    fn number(d:&[u8],p:&mut usize)->Result<usize>{let e=p.checked_add(4).ok_or_else(||fail("Invalid comment"))?;let v=u32::from_le_bytes(d.get(*p..e).ok_or_else(||fail("Invalid comment"))?.try_into()?);*p=e;Ok(v as usize)}
    fn item<'a>(d:&'a[u8],p:&mut usize)->Result<&'a[u8]>{let n=number(d,p)?;let e=p.checked_add(n).ok_or_else(||fail("Invalid comment"))?;let s=d.get(*p..e).ok_or_else(||fail("Invalid comment"))?;*p=e;Ok(s)}
    fn append(v:&mut Vec<u8>,s:&[u8]){v.extend_from_slice(&(s.len() as u32).to_le_bytes());v.extend_from_slice(s);}
    let mut tags=Vec::new(); let vendor;
    if let Some(d)=data{let mut p=0;vendor=item(d,&mut p)?.to_vec();let n=number(d,&mut p)?;for _ in 0..n{let s=item(d,&mut p)?;if s.split(|b|*b==b'=').next().unwrap_or(&[]).eq_ignore_ascii_case(b"RF_QUANTIZATION_GAIN"){return Err(fail("Input already has RF_QUANTIZATION_GAIN; refusing repeated reduction"))}tags.push(s.to_vec());}}
    else{vendor=b"RF-BitReduce".to_vec();}
    tags.push(format!("RF_QUANTIZATION_GAIN={gain:.17}").into_bytes());
    tags.push(format!("RF_QUANTIZATION_BITS={bits}").into_bytes());
    tags.push(b"RF_QUANTIZATION_METHOD=optimized_round_no_dither".to_vec());
    let mut out=Vec::new();append(&mut out,&vendor);out.extend_from_slice(&(tags.len() as u32).to_le_bytes());for t in tags{append(&mut out,&t);}Ok(out)
}
#[cfg(test)]
fn merge_metadata(encoded:&Path,output:&Path,original:&Header,gain:f64,bits:u32)->Result<()>{
    let new=header(encoded)?;
    if (new.rate,new.channels,new.bits,new.samples)!=(original.rate,original.channels,original.bits,original.samples) && !(original.samples==0 && (new.rate,new.channels,new.bits)==(original.rate,original.channels,original.bits)){return Err(fail("Output STREAMINFO mismatch"))}
    let mut blocks=vec![new.metadata[0].clone()];
    let mut has_comments=false;
    for (kind,data) in &original.metadata[1..]{
        match kind{
            0|3=>{}, // STREAMINFO and old seek offsets cannot be reused.
            4=>{if has_comments{return Err(fail("Multiple comment blocks"))}blocks.push((4,comments(Some(data),gain,bits)?));has_comments=true;},
            _=>blocks.push((*kind,data.clone())),
        }
    }
    if !has_comments{blocks.push((4,comments(None,gain,bits)?));}
    let mut r=BufReader::new(File::open(encoded)?);
    use std::io::{Seek,SeekFrom};
    let offset=4+new.metadata.iter().map(|b|4+b.1.len() as u64).sum::<u64>();
    r.seek(SeekFrom::Start(offset))?;
    let mut w=BufWriter::new(File::options().write(true).create_new(true).open(output)?);
    w.write_all(b"fLaC")?;
    for (i,(kind,data)) in blocks.iter().enumerate(){block(&mut w,*kind,data,i+1==blocks.len())?;}
    let bytes=fs::metadata(encoded)?.len().saturating_sub(offset);
    let mut progress=Progress::new("[3/4] Finalizing FLAC", "B", Some(bytes));
    let mut buffer=vec![0u8;1024*1024];
    loop {
        let n=r.read(&mut buffer)?;
        if n==0 {break}
        w.write_all(&buffer[..n])?;
        progress.advance(n as u64);
    }
    w.flush()?;
    progress.finish();
    Ok(())
}
struct Temp(PathBuf);
impl Drop for Temp{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
fn run()->Result<()>{
    run_args(env::args_os().skip(1))
}
fn available_threads()->u32 {
    std::thread::available_parallelism().map(|n|n.get().min(u32::MAX as usize) as u32).unwrap_or(1)
}
// Conversion overlaps encoder and decoder. Share the logical CPU budget
// instead of hard-coding eight or oversubscribing both pools by default.
fn auto_threads()->u32 { available_threads().div_ceil(2).clamp(1,64) }
fn auto_decode_threads()->u32 { (available_threads()/2).clamp(1,64) }
fn auto_scan_threads()->u32 { available_threads().clamp(1,64) }
fn run_args(mut args:impl Iterator<Item=std::ffi::OsString>)->Result<()>{
    let total_started=Instant::now();
    let input=match args.next(){
        Some(a) if a=="--benchmark" || a=="benchmark"=>return benchmark::run(args),
        Some(a) if a!="--help" && a!="-h"=>PathBuf::from(a),
        _=>{println!("Usage: rf-bitreduce INPUT.flac OUTPUT.flac [--bits 6] [--headroom 0.95] [--threads auto|1..64] [--decode-threads auto|1..64] [--scan-threads auto|1..64] [--verify-threads auto|1..64] [--hash-threads auto|1..8] [--rf-rate HZ] [--verbose|-v|--debug]\n       rf-bitreduce --benchmark INPUT.flac [--samples 100000000] [--runs 3] [--threads 1,2,4,8,10,16,20] [--bits 6] [--headroom 0.95]");return Ok(())}
    };
    let output=PathBuf::from(args.next().ok_or_else(||fail("Missing output path"))?);
    let mut bits=6u32;let mut headroom=0.95f64;
    let mut threads=auto_threads();
    let mut decode_threads=auto_decode_threads();
    let mut scan_threads=auto_scan_threads();
    let mut hash_threads=(available_threads()/6).clamp(1,4);
    let mut verify_threads=None::<u32>;
    let mut rf_rate_override:Option<f64>=None;
    let mut verbose=false;
    while let Some(a)=args.next(){if matches!(a.to_str(),Some("--verbose"|"-v"|"--debug")){verbose=true;continue;}let v=args.next().ok_or_else(||fail("Missing option value"))?;let v=v.to_str().ok_or_else(||fail("Invalid option value"))?;match a.to_str(){Some("--bits")=>bits=v.parse()?,Some("--headroom")=>headroom=v.parse()?,Some("--threads")=>threads=if v=="auto"{auto_threads()}else{v.parse()?},Some("--decode-threads")=>decode_threads=if v=="auto"{auto_decode_threads()}else{v.parse()?},Some("--scan-threads")=>scan_threads=if v=="auto"{auto_scan_threads()}else{v.parse()?},Some("--hash-threads")=>hash_threads=if v=="auto"{(available_threads()/6).clamp(1,4)}else{v.parse()?},Some("--verify-threads")=>verify_threads=if v=="auto"{None}else{Some(v.parse()?)},Some("--rf-rate")=>rf_rate_override=Some(v.parse()?),_=>return Err(fail("Unknown option"))}}
    if !(2..=15).contains(&bits)|| !headroom.is_finite()||headroom<=0.0||headroom>1.0{return Err(fail("Invalid bits or headroom"))}
    if !(1..=64).contains(&threads){return Err(fail("Threads must be auto or an integer from 1 to 64"))}
    if !(1..=64).contains(&decode_threads)||!(1..=64).contains(&scan_threads){return Err(fail("Decode and scan threads must be auto or an integer from 1 to 64"))}
    if !(1..=8).contains(&hash_threads){return Err(fail("Hash threads must be auto or an integer from 1 to 8"))}
    let verify_threads=verify_threads.unwrap_or_else(||available_threads().saturating_sub(hash_threads+1).clamp(1,64));
    if !(1..=64).contains(&verify_threads){return Err(fail("Verify threads must be auto or an integer from 1 to 64"))}
    if output.exists(){return Err(fail("Output already exists"))}
    let h=long_stream::resolved_header(&input,verbose)?;
    let pool=hash_pool(hash_threads)?;
    if verbose {eprintln!("BLAKE3 hash workers: {hash_threads}");}
    if h.bits!=16{return Err(fail("Only 16-bit native FLAC input is supported in this release"))}
    // Validate comments before any expensive processing.
    comments(h.metadata.iter().find(|b|b.0==4).map(|b|b.1.as_slice()),1.0,bits)?;
    if rf_rate_override.is_some_and(|r|!r.is_finite()||r<=0.0){return Err(fail("RF rate must be a positive finite frequency in Hz"))}
    let rf_rate=rf_rate_override.or_else(||tagged_rf_rate(&h));
    match rf_rate {
        Some(rate)=>eprintln!("RF sample rate: {:.6} MSPS{}; video duration: {}",rate/1e6,if rf_rate_override.is_some(){" (override)"}else{" (metadata)"},if h.samples==0{"unknown".into()}else{video_clock(h.samples as f64/rate)}),
        None=>eprintln!("RF sample rate unavailable; use --rf-rate HZ for true video time."),
    }
    let actual_decode_threads=parallel::worker_count(&h,decode_threads);
    if verbose {eprintln!("Logical CPUs available: {}",available_threads());}
    if verbose {eprintln!("Peak scan workers: {} (requested {scan_threads}); decoder workers: {actual_decode_threads} (requested {decode_threads})",parallel::peak_workers(&h,scan_threads));}
    let mut scan=Progress::with_rate("[1/4] Scanning peaks", "S", Some(h.samples),rf_rate);
    // Frame CRCs and sequence checks still run here. The full source MD5
    // is checked on the actual conversion pass, before output publication.
    let (count,min,max)=parallel::scan_peaks(&input,&h,scan_threads,false,|frames|scan.advance(frames))?;
    if count==0||count%h.channels as u64!=0||(h.samples!=0&&count/h.channels as u64!=h.samples){return Err(fail("Input sample count mismatch"))}
    scan.finish();
    let step=(1i32<<(16-bits)) as f64;
    let positive=((1i32<<(bits-1))-1) as f64*step;
    let negative=(1i32<<(bits-1)) as f64*step;
    let gain=if min==0&&max==0{1.0}else{let p=if max>0{positive/max as f64}else{f64::INFINITY};let n=if min<0{negative/(-(min as f64))}else{f64::INFINITY};headroom*p.min(n)};
    if verbose {eprintln!("Peak range: {min}..{max}; gain: {gain:.9}; effective bits: {bits}");}
    let parent=output.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir=parent.join(format!(".rf-bitreduce-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
    fs::create_dir(&dir)?;let temp=Temp(dir);let final_path=temp.0.join("encoded.flac");
    let desired_metadata=metadata::desired(&h,gain,bits,count/h.channels as u64)?;
    let mut reservation=metadata::Reservation::new(&desired_metadata)?;
    if verbose {eprintln!("FLAC compression level: 8; encoder threads: {threads}");}
    let mut encode_progress=Progress::with_rate("[2/4] Quantizing and encoding", "S", Some(count/h.channels as u64),rf_rate);
    let mut encoder=Encoder::new_padded(&final_path,h.rate,h.channels,count/h.channels as u64,threads,&mut reservation)?;
    let started=Instant::now();
    // Workers now return owned, already quantized PCM. Limit the handoff
    // queue to two ranges; the encoder still submits million-frame blocks.
    const BATCH_FRAMES:usize=1_048_576;
    const QUEUE_DEPTH:usize=2;
    let (expected_hash,processed,encoded_count,producer_time,prepare_time,send_wait,receive_wait,encoder_time)=std::thread::scope(|scope|->Result<_>{
        let (tx,rx)=std::sync::mpsc::sync_channel::<Vec<i32>>(QUEUE_DEPTH);
        let channels=h.channels;
        let input_path=&input;
        let input_header=&h;
        let hash_pool=pool.as_ref();
        let producer=scope.spawn(move ||->std::result::Result<_,String>{
            let result=(||->Result<_>{
                let start=Instant::now();
                let table=quantization_table(gain,bits);
                let mut hash=blake3::Hasher::new();
                let mut prepare_time=Duration::ZERO;
                let mut send_wait=Duration::ZERO;
                let count=parallel::decode_prepared(input_path,input_header,decode_threads,Some(&table),None,|pcm,_|{
                    let t=Instant::now();
                    hash_pcm_fast(&mut hash,&pcm,hash_pool);
                    prepare_time+=t.elapsed();
                    let t=Instant::now();
                    tx.send(pcm).map_err(|_|fail("Encoder stopped receiving PCM"))?;
                    send_wait+=t.elapsed();
                    Ok(())
                })?;
                Ok((hash.finalize(),count,start.elapsed(),prepare_time,send_wait))
            })();
            result.map_err(|e|e.to_string())
        });
        let mut receive_wait=Duration::ZERO;
        let mut encoder_time=Duration::ZERO;
        let mut encoded_count=0u64;
        let consumer=(||->Result<()>{
            loop {
                let t=Instant::now();
                let next=rx.recv();
                receive_wait+=t.elapsed();
                let batch=match next {Ok(batch)=>batch,Err(_)=>break};
                if batch.len()%channels as usize!=0{return Err(fail("Incomplete PCM frame"))}
                for part in batch.chunks(BATCH_FRAMES*channels as usize){
                    let frames=(part.len()/channels as usize) as u32;
                    let t=Instant::now();
                    encoder.write(part,frames)?;
                    encoder_time+=t.elapsed();
                    encoded_count+=part.len() as u64;
                    encode_progress.advance(frames as u64);
                }
            }
            Ok(())
        })();
        // On encoder failure unblock a producer waiting on a full queue.
        drop(rx);
        let produced=producer.join().map_err(|_|fail("PCM producer panicked"))?;
        consumer?;
        let (hash,processed,producer_time,prepare_time,send_wait)=produced.map_err(|e|fail(&e))?;
        let t=Instant::now();
        encoder.finish()?;
        encoder_time+=t.elapsed();
        Ok((hash,processed,encoded_count,producer_time,prepare_time,send_wait,receive_wait,encoder_time))
    })?;
    if processed!=count||encoded_count!=count{return Err(fail("Input or encoded sample count changed"))}
    encode_progress.finish();
    if verbose {
    eprintln!("Encoding wall time: {:.2}s",started.elapsed().as_secs_f64());
    eprintln!("Producer: decode+quantize+MD5/other {:.2}s | BLAKE3 {:.2}s | queue wait {:.2}s",
        producer_time.saturating_sub(prepare_time+send_wait).as_secs_f64(),prepare_time.as_secs_f64(),send_wait.as_secs_f64());
    eprintln!("Consumer: waiting for PCM {:.2}s | FLAC encoder (including worker waits) {:.2}s",
        receive_wait.as_secs_f64(),encoder_time.as_secs_f64());
    }
    drop(reservation);
    metadata::rewrite(&final_path,&h,&desired_metadata,count/h.channels as u64)?;
    let mut output_header=header(&final_path)?;
    // STREAMINFO is zero for an oversized count; we know the exact count
    // from the input pass. Verify the entire output against that count.
    output_header.samples=count/h.channels as u64;
    if verbose {eprintln!("Verification decoder workers: {} (requested {verify_threads})",parallel::worker_count(&output_header,verify_threads));}
    let mut verify_progress=Progress::with_rate("[4/4] Verifying output", "S", Some(count/h.channels as u64),rf_rate);
    let mut actual_hash=blake3::Hasher::new();
    let mask=(1i32<<(16-bits))-1;
    let verify_started=Instant::now();
    let mut verify_hash_time=Duration::ZERO;
    let (verified,md5_time)=parallel::verify_ordered(&final_path,&output_header,verify_threads,mask,|pcm,frames|{
        let t=Instant::now();
        hash_pcm_fast(&mut actual_hash,&pcm,pool.as_ref());
        verify_hash_time+=t.elapsed();
        verify_progress.advance(frames as u64);
        Ok(())
    })?;
    if verified!=count{return Err(fail("Output sample count mismatch"))}
    if actual_hash.finalize()!=expected_hash{return Err(fail("Output PCM hash mismatch"))}
    fs::hard_link(&final_path,&output)?;
    verify_progress.finish();
    if verbose {
    eprintln!("Verification wall time: {:.2}s | BLAKE3 {:.2}s | MD5 {}",
        verify_started.elapsed().as_secs_f64(),verify_hash_time.as_secs_f64(),
        md5_time.map(|t|format!("{:.2}s (overlapped)",t.as_secs_f64())).unwrap_or_else(||"native sequential / unavailable".into()));
    eprintln!("Verified quantized PCM: BLAKE3 {}",expected_hash.to_hex());
    } else {
        eprintln!("Output verification passed.");
    }
    let before=fs::metadata(&input)?.len();let after=fs::metadata(&output)?.len();
    if verbose {println!("Samples per channel: {}",count/h.channels as u64);}
    println!("FLAC ({bits} effective bits): {} -> {} bytes ({:.2}% saved)",before,after,100.0*(1.0-after as f64/before as f64));
    let seconds=total_started.elapsed().as_secs_f64();
    if let Some(rate)=rf_rate {
        println!("Total conversion: {:.2}s | {:.2}x realtime (all stages)",seconds,count as f64/h.channels as f64/rate/seconds.max(1e-9));
    }else{println!("Total conversion: {:.2}s",seconds);}
    Ok(())
}
fn main(){if let Err(e)=run(){eprintln!("Error: {e}");std::process::exit(1)}}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn native_flac_roundtrip() {
        let dir=std::env::temp_dir().join(format!("rf-bitreduce-test-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let temp=Temp(dir);
        let path=temp.0.join("RF test - é.flac");
        let pcm:Vec<i32>=(0..20000).map(|i|((i%64)-32)*1024).collect();
        let mut e=Encoder::new(&path,40000,2,10000,4).unwrap();
        e.write(&pcm,10000).unwrap();
        e.finish().unwrap();
        let h=header(&path).unwrap();
        assert_eq!((h.rate,h.channels,h.bits,h.samples),(40000,2,16,10000));
        let mut decoded=Vec::new();
        assert_eq!(decode(&path,2,|p,_|{decoded.extend_from_slice(p);Ok(())}).unwrap(),20000);
        assert_eq!(decoded,pcm);
        let merged=temp.0.join("merged.flac");
        merge_metadata(&path,&merged,&h,2.5,6).unwrap();
        assert_eq!(decode(&merged,2,|_,_|Ok(())).unwrap(),20000);
        let tags=header(&merged).unwrap().metadata.into_iter().find(|b|b.0==4).unwrap().1;
        assert!(tags.windows(b"RF_QUANTIZATION_BITS=6".len()).any(|x|x==b"RF_QUANTIZATION_BITS=6"));
    }
    #[test]
    fn full_conversion() {
        let dir=std::env::temp_dir().join(format!("rf-bitreduce-e2e-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let temp=Temp(dir);
        let encoded=temp.0.join("fixture.flac");
        let input=temp.0.join("input.flac");
        let output=temp.0.join("output.flac");
        let pcm:Vec<i32>=(0..2_200_000).map(|i|((((i as i64)*7919%24576) as i32)-12288)&!15).collect();
        let mut e=Encoder::new(&encoded,40000,1,pcm.len() as u64,1).unwrap();
        e.write(&pcm,pcm.len() as u32).unwrap();
        e.finish().unwrap();
        // Install representative RF capture metadata, without quantization tags.
        let h=header(&encoded).unwrap();
        let mut tags=Vec::new();
        let vendor=b"RF fixture";
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        let values=["RF_SAMPLE_RATE_KHZ=40000","RF_SAMPLE_RATE=40000000","RF_TOTAL_SAMPLES=2200000","DURATION_SECONDS=0.055000"];
        tags.extend_from_slice(&(values.len() as u32).to_le_bytes());
        for v in values {tags.extend_from_slice(&(v.len() as u32).to_le_bytes());tags.extend_from_slice(v.as_bytes());}
        let mut reader=BufReader::new(File::open(&encoded).unwrap());
        use std::io::{Seek,SeekFrom};
        reader.seek(SeekFrom::Start(4+h.metadata.iter().map(|b|4+b.1.len() as u64).sum::<u64>())).unwrap();
        let mut writer=BufWriter::new(File::create(&input).unwrap());
        writer.write_all(b"fLaC").unwrap();
        block(&mut writer,0,&h.metadata[0].1,false).unwrap();
        block(&mut writer,4,&tags,true).unwrap();
        io::copy(&mut reader,&mut writer).unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(tagged_rf_rate(&header(&input).unwrap()),Some(40_000_000.0));
        let original=fs::read(&input).unwrap();
        let args=vec![input.clone().into_os_string(),output.clone().into_os_string(),"--threads".into(),"4".into(),"--decode-threads".into(),"4".into()];
        run_args(args.clone().into_iter()).unwrap();
        assert_eq!(fs::read(&input).unwrap(),original);
        let result=header(&output).unwrap();
        assert_eq!((result.rate,result.channels,result.bits,result.samples),(40000,1,16,2200000));
        let tags=&result.metadata.iter().find(|b|b.0==4).unwrap().1;
        for v in values {assert!(tags.windows(v.len()).any(|x|x==v.as_bytes()));}
        let mut decoded=Vec::new();
        assert_eq!(decode(&output,1,|p,_|{decoded.extend_from_slice(p);Ok(())}).unwrap(),2200000);
        let min=*pcm.iter().min().unwrap() as f64;
        let max=*pcm.iter().max().unwrap() as f64;
        let gain=0.95*(31744.0/max).min(-32768.0/min);
        let expected:Vec<i32>=pcm.iter().map(|&x|quantize(x as i16,gain,6) as i32).collect();
        assert_eq!(decoded,expected);
        let single=temp.0.join("single-thread.flac");
        run_args(vec![input.clone().into_os_string(),single.clone().into_os_string(),"--threads".into(),"1".into(),"--decode-threads".into(),"1".into(),"--verbose".into()].into_iter()).unwrap();
        let mut single_pcm=Vec::new();
        decode(&single,1,|p,_|{single_pcm.extend_from_slice(p);Ok(())}).unwrap();
        assert_eq!(single_pcm,decoded);
        eprintln!("Verified identical PCM for single-thread and four-thread compression");
        assert!(fs::metadata(&output).unwrap().len()<original.len() as u64);
        let saved=fs::read(&output).unwrap();
        assert!(run_args(args.into_iter()).is_err());
        assert_eq!(fs::read(&output).unwrap(),saved);
        eprintln!("RF full conversion verified: {} -> {} bytes",original.len(),saved.len());
    }
    #[test]
    fn progress_clock() {
        assert_eq!(clock(3661.0), "01:01:01");
        assert_eq!(clock(f64::NAN), "--:--:--");
        assert_eq!(video_clock(1_950_351_360f64/40_000_000.0),"00:00:48.758");
        assert_eq!(video_clock(3661.125),"01:01:01.125");
    }
    #[test]
    fn lookup_matches_original_quantizer() {
        for (gain,bits) in [(2.227895981,6),(0.95,7),(2.5,8)] {
            let table=quantization_table(gain,bits);
            for x in i16::MIN..=i16::MAX {
                assert_eq!(table[x as u16 as usize],quantize(x,gain,bits) as i32);
            }
        }
    }
    #[test]
    fn parallel_hash_matches_previous_algorithm(){
        let pcm:Vec<i32>=(0..1_100_123).map(|i|(i%64-32)*1024).collect();
        let pool=hash_pool(3).unwrap();
        let mut a=blake3::Hasher::new();
        hash_pcm(&mut a,&pcm);
        let mut b=blake3::Hasher::new();
        for part in pcm.chunks(512_003){hash_pcm_fast(&mut b,part,pool.as_ref());}
        assert_eq!(a.finalize(),b.finalize());
    }
    #[test]
    fn pcm_hash_is_chunk_independent_and_detects_changes() {
        let pcm=[-32768,0,1024,31744];
        let mut whole=blake3::Hasher::new();
        hash_pcm(&mut whole,&pcm);
        let mut chunks=blake3::Hasher::new();
        hash_pcm(&mut chunks,&pcm[..1]);
        hash_pcm(&mut chunks,&pcm[1..]);
        assert_eq!(whole.finalize(),chunks.finalize());
        let mut changed=blake3::Hasher::new();
        hash_pcm(&mut changed,&[-32768,0,2048,31744]);
        assert_ne!(whole.finalize(),changed.finalize());
    }
    #[test]fn levels(){for x in i16::MIN..=i16::MAX{assert_eq!(quantize(x,1.0,6)%1024,0);}}
    #[test]fn endpoints(){assert_eq!(quantize(-32768,1.0,6),-32768);assert_eq!(quantize(32767,1.0,6),31744);}
    #[test]fn rounding(){assert_eq!(quantize(700,1.0,6),1024);assert_eq!(quantize(-700,1.0,6),-1024);}
}
