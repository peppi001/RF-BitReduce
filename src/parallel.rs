//! Bounded parallel decoding of disjoint, ordered native FLAC sample ranges.
use super::*;
use md5::{Digest, Md5};
use std::sync::atomic::{AtomicU64, Ordering};

// Limit each worker to 32 MiB of decoded PCM (less for the test fixtures).
#[cfg(not(test))]
const RANGE_SAMPLES: usize = 8 * 1024 * 1024;
#[cfg(test)]
const RANGE_SAMPLES: usize = 262_147;

fn range_frames(channels: u32) -> u64 {
    (RANGE_SAMPLES / channels as usize).max(1) as u64
}

// Bound aggregate worker PCM+MD5 buffers to roughly 384 MiB as core counts rise.
fn prepared_frames(channels:u32,workers:u32)->u64 {
    let budget=384usize*1024*1024;
    let per_worker=budget/(workers.max(1) as usize)/6;
    let samples=RANGE_SAMPLES.min(per_worker.max(262_144));
    (samples/channels as usize).max(1) as u64
}

// Portable fallback; LLVM can vectorize the independent reductions.
fn peak_scalar(pcm:&[i32])->(i32,i32){
    let mut lo=0;let mut hi=0;
    for &x in pcm{lo=lo.min(x);hi=hi.max(x);}
    (lo,hi)
}

#[cfg(target_arch="x86_64")]
#[target_feature(enable="avx2")]
unsafe fn peak_avx2(pcm:&[i32])->(i32,i32){
    use std::arch::x86_64::*;
    let z=_mm256_setzero_si256();
    let mut lo0=z;let mut lo1=z;let mut lo2=z;let mut lo3=z;
    let mut hi0=z;let mut hi1=z;let mut hi2=z;let mut hi3=z;
    let mut i=0;
    while i+32<=pcm.len(){
        let ptr=pcm.as_ptr().add(i);
        let a=_mm256_loadu_si256(ptr.cast());
        let b=_mm256_loadu_si256(ptr.add(8).cast());
        let c=_mm256_loadu_si256(ptr.add(16).cast());
        let d=_mm256_loadu_si256(ptr.add(24).cast());
        lo0=_mm256_min_epi32(lo0,a);hi0=_mm256_max_epi32(hi0,a);
        lo1=_mm256_min_epi32(lo1,b);hi1=_mm256_max_epi32(hi1,b);
        lo2=_mm256_min_epi32(lo2,c);hi2=_mm256_max_epi32(hi2,c);
        lo3=_mm256_min_epi32(lo3,d);hi3=_mm256_max_epi32(hi3,d);
        i+=32;
    }
    let lo=_mm256_min_epi32(_mm256_min_epi32(lo0,lo1),_mm256_min_epi32(lo2,lo3));
    let hi=_mm256_max_epi32(_mm256_max_epi32(hi0,hi1),_mm256_max_epi32(hi2,hi3));
    let mut lows=[0i32;8];let mut highs=[0i32;8];
    _mm256_storeu_si256(lows.as_mut_ptr().cast(),lo);
    _mm256_storeu_si256(highs.as_mut_ptr().cast(),hi);
    let (tail_lo,tail_hi)=peak_scalar(&pcm[i..]);
    (tail_lo.min(*lows.iter().min().unwrap()),tail_hi.max(*highs.iter().max().unwrap()))
}

fn peak_pair(pcm:&[i32])->(i32,i32){
    #[cfg(target_arch="x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") && pcm.len()>=32 {
        return unsafe{peak_avx2(pcm)}
    }
    peak_scalar(pcm)
}

// FLAC samples are signed 16-bit. Pack native i32 decoder output into
// the exact little-endian MD5 byte representation with runtime AVX2.
#[cfg(target_arch="x86_64")]
#[target_feature(enable="avx2")]
unsafe fn pack_avx2(src:&[i32],dst:*mut i16){
    use std::arch::x86_64::*;
    let mut i=0;
    while i+16<=src.len(){
        let a=_mm256_loadu_si256(src.as_ptr().add(i).cast());
        let b=_mm256_loadu_si256(src.as_ptr().add(i+8).cast());
        // PACKSSDW is lane-local; restore the original sample order.
        let packed=_mm256_permute4x64_epi64::<0xd8>(_mm256_packs_epi32(a,b));
        _mm256_storeu_si256(dst.add(i).cast(),packed);
        i+=16;
    }
    for (j,&x) in src[i..].iter().enumerate(){dst.add(i+j).write(x as i16);}
}
fn append_packed(dst:&mut Vec<i16>,src:&[i32]){
    #[cfg(target_arch="x86_64")]
    if src.len()>=16&&std::arch::is_x86_feature_detected!("avx2"){
        let start=dst.len();
        dst.reserve(src.len());
        // The FLAC frame format check guarantees 16-bit sample values.
        unsafe {
            pack_avx2(src,dst.as_mut_ptr().add(start));
            dst.set_len(start+src.len());
        }
        return
    }
    dst.extend(src.iter().map(|&x|(x as i16).to_le()));
}

pub(super) fn worker_count(h: &Header, requested: u32) -> u32 {
    if h.samples == 0 || h.channels == 0 { return 1; }
    let size = range_frames(h.channels);
    let ranges = 1 + (h.samples - 1) / size;
    requested.max(1).min(ranges.min(u32::MAX as u64) as u32)
}

struct RangeData {
    pcm: Vec<i32>,
    packed: Vec<i16>,
    min: i16,
    max: i16,
}
#[derive(Clone, Copy)]
enum RangeMode<'a> { Pcm { table: Option<&'a [i32]>, mask: Option<i32>, md5: bool }, Peaks { md5: bool } }

struct RangeContext<'a> {
    rate: u32,
    channels: u32,
    next: u64,
    end: u64,
    last: bool,
    data: RangeData,
    mode: RangeMode<'a>,
    progress: Option<&'a AtomicU64>,
    pending: u64,
    error: Option<String>,
}

unsafe extern "C" fn write_range(
    _: *const flac::FLAC__StreamDecoder,
    frame: *const flac::FLAC__Frame,
    planes: *const *const i32,
    user: *mut c_void,
) -> flac::FLAC__StreamDecoderWriteStatus {
    let c = &mut *user.cast::<RangeContext<'_>>();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        // seek_absolute may deliver a partial first frame. Its callback header
        // is authoritative, not stream_decoder_get_blocksize().
        let header = &(*frame).header;
        let frames = header.blocksize as u64;
        if header.channels != c.channels || header.bits_per_sample != 16
            || header.sample_rate != c.rate || frames == 0
            || header.number_type != flac::FLAC__FRAME_NUMBER_TYPE_SAMPLE_NUMBER
            || header.number.sample_number != c.next {
            return Err(fail("FLAC frame format or sample sequence mismatch in parallel range"));
        }
        let remaining = c.end.saturating_sub(c.next);
        if remaining == 0 || (c.last && frames > remaining) {
            return Err(fail("FLAC contains more samples than declared"));
        }
        let n = remaining.min(frames) as usize;
        let channels = c.channels as usize;
        let planes = std::slice::from_raw_parts(planes, channels);
        match c.mode {
            RangeMode::Pcm { table, mask, md5 } => {
                if channels == 1 {
                    let samples=std::slice::from_raw_parts(planes[0],n);
                    if let Some(mask)=mask {
                        if samples.iter().any(|&x|x&mask!=0){return Err(fail("Invalid output quantization"))}
                    }
                    if md5 {
                        append_packed(&mut c.data.packed,samples);
                    }
                    if let Some(table)=table {
                        c.data.pcm.extend(samples.iter().map(|&x|table[x as u16 as usize]));
                    } else {
                        c.data.pcm.extend_from_slice(samples);
                    }
                } else {
                    for i in 0..n {
                        for &plane in planes {
                            let x=*plane.add(i);
                            if mask.is_some_and(|m|x&m!=0){return Err(fail("Invalid output quantization"))}
                            if md5 {c.data.packed.push((x as i16).to_le());}
                            c.data.pcm.push(if let Some(table)=table{table[x as u16 as usize]}else{x});
                        }
                    }
                }
            }
            RangeMode::Peaks { md5 } => {
                // Reduce peaks on the decoder worker. No i32 PCM copy or
                // serial sample-by-sample peak search in the caller.
                for &plane in planes {
                    let samples=std::slice::from_raw_parts(plane,n);
                    let (lo,hi)=peak_pair(samples);
                    c.data.min=c.data.min.min(lo as i16);
                    c.data.max=c.data.max.max(hi as i16);
                }
                // Prepare the original FLAC MD5 byte stream on each worker;
                // only the ordered digest update itself must remain serial.
                if md5 {
                    if channels==1 {
                        append_packed(&mut c.data.packed,std::slice::from_raw_parts(planes[0],n));
                    } else {
                        for i in 0..n {
                            for &plane in planes {c.data.packed.push((*plane.add(i) as i16).to_le());}
                        }
                    }
                }
            }
        }
        c.next += n as u64;
        if let Some(progress)=c.progress {
            c.pending+=n as u64;
            if c.pending>=262_144 {
                progress.fetch_add(c.pending,Ordering::Relaxed);
                c.pending=0;
            }
        }
        Ok(())
    }));
    match result {
        Ok(Ok(())) => flac::FLAC__STREAM_DECODER_WRITE_STATUS_CONTINUE,
        Ok(Err(e)) => {
            c.error = Some(e.to_string());
            flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT
        }
        Err(_) => {
            c.error = Some("Parallel decoder callback panicked".into());
            flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT
        }
    }
}

unsafe extern "C" fn range_error(
    _: *const flac::FLAC__StreamDecoder,
    status: flac::FLAC__StreamDecoderErrorStatus,
    user: *mut c_void,
) {
    (*user.cast::<RangeContext<'_>>()).error = Some(format!("FLAC range decoder error: {status:?}"));
}

fn decode_range(path: &Path, h: &Header, start: u64, end: u64, mode: RangeMode<'_>) -> Result<RangeData> {
    decode_range_progress(path,h,start,end,mode,None)
}
fn decode_range_progress<'a>(path:&Path,h:&Header,start:u64,end:u64,mode:RangeMode<'a>,progress:Option<&'a AtomicU64>)->Result<RangeData>{
    let name = path_cstr(path)?;
    let expected = usize::try_from((end-start).checked_mul(h.channels as u64).ok_or_else(||fail("Range size overflow"))?)?;
    let mut data=RangeData{pcm:Vec::new(),packed:Vec::new(),min:0,max:0};
    match mode {
        RangeMode::Pcm {md5,..} => {
            data.pcm.try_reserve_exact(expected).map_err(|_|fail("Could not allocate FLAC range buffer"))?;
            if md5 {data.packed.try_reserve_exact(expected).map_err(|_|fail("Could not allocate FLAC MD5 buffer"))?;}
        }
        RangeMode::Peaks { md5:true } => data.packed.try_reserve_exact(expected).map_err(|_|fail("Could not allocate peak MD5 buffer"))?,
        RangeMode::Peaks { md5:false } => {}
    }
    let mut context = RangeContext {
        rate:h.rate, channels:h.channels, next:start, end, last:end==h.samples, data, mode, progress, pending:0, error:None,
    };
    unsafe {
        let decoder=Decoder(flac::FLAC__stream_decoder_new());
        if decoder.0.is_null() { return Err(fail("Could not allocate parallel decoder")); }
        // Per-range MD5 is not meaningful; the ordered consumer checks the
        // full native 16-bit PCM against the original STREAMINFO MD5.
        if flac::FLAC__stream_decoder_set_md5_checking(decoder.0,0)==0 {
            return Err(fail("Could not configure range decoder"));
        }
        let status=flac::FLAC__stream_decoder_init_file(
            decoder.0,name.as_ptr(),Some(write_range),None,Some(range_error),
            (&mut context as *mut RangeContext<'_>).cast());
        if status!=flac::FLAC__STREAM_DECODER_INIT_STATUS_OK {
            return Err(fail(&format!("Range decoder initialization failed: {status:?}")));
        }
        if flac::FLAC__stream_decoder_process_until_end_of_metadata(decoder.0)==0 {
            return Err(fail("Could not read FLAC range metadata"));
        }
        // The on-disk count may be truncated to 36 bits or zero.
        // Set only the decoder's in-memory 64-bit seek hint.
        if long_stream::rf_bitreduce_set_total_samples(decoder.0,h.samples)==0{
            return Err(fail("Could not set full FLAC sample count for seeking"));
        }
        if start!=0 && flac::FLAC__stream_decoder_seek_absolute(decoder.0,start)==0 {
            return Err(fail(&format!("FLAC seek failed at sample {start}")));
        }
        while context.error.is_none()
            && (context.next<end || context.last)
            && flac::FLAC__stream_decoder_get_state(decoder.0)!=flac::FLAC__STREAM_DECODER_END_OF_STREAM {
            if flac::FLAC__stream_decoder_process_single(decoder.0)==0 {
                if context.error.is_none(){context.error=Some("Range decoder stopped before completion".into());}
                break;
            }
        }
        let ok=flac::FLAC__stream_decoder_finish(decoder.0);
        if let Some(error)=context.error { return Err(fail(&error)); }
        let complete=match mode {
            RangeMode::Pcm {md5,..}=>context.data.pcm.len()==expected&&(!md5||context.data.packed.len()==expected),
            RangeMode::Peaks {md5:true}=>context.data.packed.len()==expected,
            RangeMode::Peaks {md5:false}=>true,
        };
        if ok==0 || context.next!=end || !complete {
            return Err(fail(&format!("Incomplete FLAC range {start}..{end}")));
        }
    }
    if let Some(progress)=context.progress {
        progress.fetch_add(context.pending,Ordering::Relaxed);
    }
    Ok(context.data)
}

// Persistent workers process interleaved range indices. Each worker may
// hold one completed range or decode the next one; zero-capacity handoffs
// bound memory and eliminate the barrier between waves. Consume in order.
fn ordered_ranges<F:FnMut(RangeData,u64)->Result<()>>(
    path:&Path,h:&Header,workers:u32,chunk:u64,mode:RangeMode<'_>,mut consume:F,
)->Result<()> {
    let ranges=1+(h.samples-1)/chunk;
    std::thread::scope(|scope|->Result<()>{
        let mut receivers=Vec::new();
        let mut jobs=Vec::new();
        for worker in 0..workers {
            let (tx,rx)=std::sync::mpsc::sync_channel::<std::result::Result<RangeData,String>>(0);
            receivers.push(rx);
            jobs.push(scope.spawn(move || {
                let mut index=u64::from(worker);
                while index<ranges {
                    let begin=index*chunk;
                    let end=begin.saturating_add(chunk).min(h.samples);
                    let result=decode_range(path,h,begin,end,mode).map_err(|e|e.to_string());
                    let failed=result.is_err();
                    if tx.send(result).is_err()||failed{break}
                    index+=u64::from(workers);
                }
            }));
        }
        let result=(||->Result<()>{
            for index in 0..ranges {
                let range=receivers[(index%u64::from(workers)) as usize].recv()
                    .map_err(|_|fail("FLAC range worker stopped"))?.map_err(|e|fail(&e))?;
                let frames=(h.samples-index*chunk).min(chunk);
                consume(range,frames)?;
            }
            Ok(())
        })();
        // Cancel blocked sends before joining, including on consumer error.
        drop(receivers);
        for job in jobs {
            job.join().map_err(|_|fail("FLAC range worker panicked"))?;
        }
        result
    })
}

fn update_md5(md5:&mut Md5,packed:&[i16]) {
    // All values were explicitly converted to LE by the worker.
    let bytes=unsafe{std::slice::from_raw_parts(packed.as_ptr().cast::<u8>(),std::mem::size_of_val(packed))};
    md5.update(bytes);
}

// Apply the LUT or validate quantization on the same worker that decodes
// the range. Return owned PCM to avoid copying it into another batch.
pub(super) fn decode_prepared<F:FnMut(Vec<i32>,u32)->Result<()>>(
    path:&Path,h:&Header,requested:u32,table:Option<&[i32]>,mask:Option<i32>,mut callback:F,
)->Result<u64>{
    if table.is_some_and(|t|t.len()!=65536){return Err(fail("Invalid quantization table"))}
    let workers=worker_count(h,requested);
    let channels=h.channels as usize;
    if workers==1 {
        // Native sequential decoder retains full STREAMINFO MD5 verification.
        let batch_size=1_048_576*channels;
        let mut batch=Vec::with_capacity(batch_size);
        let count=decode(path,h.channels,|pcm,_|{
            if let Some(mask)=mask {
                if pcm.iter().any(|&x|x&mask!=0){return Err(fail("Invalid output quantization"))}
            }
            let mut remaining=pcm;
            while !remaining.is_empty(){
                let n=(batch_size-batch.len()).min(remaining.len());
                if let Some(table)=table {
                    batch.extend(remaining[..n].iter().map(|&x|table[x as u16 as usize]));
                }else{batch.extend_from_slice(&remaining[..n]);}
                remaining=&remaining[n..];
                if batch.len()==batch_size{
                    callback(std::mem::replace(&mut batch,Vec::with_capacity(batch_size)),1_048_576)?;
                }
            }
            Ok(())
        })?;
        if !batch.is_empty(){let frames=(batch.len()/channels) as u32;callback(batch,frames)?;}
        return Ok(count)
    }
    let expected_md5=&h.metadata[0].1[18..34];
    let check_md5=expected_md5.iter().any(|&b|b!=0);
    let mut md5=Md5::new();
    let mut count=0u64;
    let mode=RangeMode::Pcm{table,mask,md5:check_md5};
    ordered_ranges(path,h,workers,prepared_frames(h.channels,workers),mode,|range,frames|{
        if check_md5{update_md5(&mut md5,&range.packed);}
        drop(range.packed);
        count+=range.pcm.len() as u64;
        callback(range.pcm,frames as u32)?;
        Ok(())
    })?;
    if count!=h.samples*h.channels as u64{return Err(fail("Parallel FLAC sample count mismatch"))}
    if check_md5 && &md5.finalize()[..]!=expected_md5{return Err(fail("Parallel FLAC full-stream MD5 mismatch"))}
    Ok(count)
}

// Verification runs a dedicated ordered MD5 consumer concurrently with
// BLAKE3 and the range decoders. No second decode or duplicated PCM buffer
// is needed. The bounded queue prevents memory growth on slow MD5 systems.
pub(super) fn verify_ordered<F:FnMut(Vec<i32>,u32)->Result<()>>(
    path:&Path,h:&Header,requested:u32,mask:i32,mut callback:F,
)->Result<(u64,Option<Duration>)>{
    let workers=worker_count(h,requested);
    if workers==1{
        return Ok((decode_prepared(path,h,1,None,Some(mask),callback)?,None))
    }
    let expected=&h.metadata[0].1[18..34];
    let check_md5=expected.iter().any(|&b|b!=0);
    if !check_md5{
        return Ok((decode_prepared(path,h,workers,None,Some(mask),callback)?,None))
    }
    std::thread::scope(|scope|->Result<_>{
        let (tx,rx)=std::sync::mpsc::sync_channel::<Vec<i16>>(2);
        let job=scope.spawn(move ||{
            let mut md5=Md5::new();
            let mut elapsed=Duration::ZERO;
            while let Ok(packed)=rx.recv(){
                let started=Instant::now();
                update_md5(&mut md5,&packed);
                elapsed+=started.elapsed();
            }
            (md5.finalize(),elapsed)
        });
        let mut count=0u64;
        let result=ordered_ranges(path,h,workers,prepared_frames(h.channels,workers),
            RangeMode::Pcm{table:None,mask:Some(mask),md5:true},|range,frames|{
                tx.send(range.packed).map_err(|_|fail("Verification MD5 worker stopped"))?;
                count+=range.pcm.len() as u64;
                callback(range.pcm,frames as u32)?;
                Ok(())
            });
        drop(tx);
        let (digest,elapsed)=job.join().map_err(|_|fail("Verification MD5 worker panicked"))?;
        result?;
        if count!=h.samples*h.channels as u64{return Err(fail("Verification sample count mismatch"))}
        if &digest[..]!=expected{return Err(fail("Verification full-stream MD5 mismatch"))}
        Ok((count,Some(elapsed)))
    })
}

#[cfg(test)]
fn decode_ordered<F:FnMut(&[i32],u32)->Result<()>>(
    path:&Path,h:&Header,requested:u32,mut callback:F,
)->Result<u64>{
    decode_prepared(path,h,requested,None,None,|pcm,frames|callback(&pcm,frames))
}

// A peak-only worker can use twice the previous sample range while retaining
// the same 32 MiB memory bound (packed i16 instead of decoded i32).
fn peak_range_frames(channels:u32)->u64 {
    range_frames(channels)*2
}

pub(super) fn peak_workers(h:&Header,requested:u32)->u32 {
    if h.samples==0 || h.channels==0{return 1}
    // Keep at least a million samples per scan worker on real captures.
    // Tests use smaller ranges to exercise the parallel path.
    #[cfg(not(test))]
    let minimum=1_048_576u64;
    #[cfg(test)]
    let minimum=65_536u64;
    let ranges=1+(h.samples-1)/minimum;
    requested.max(1).min(ranges.min(u32::MAX as u64) as u32)
}

// Peak-only scan: each worker opens the input once and decodes one
// contiguous range, with a single initial seek. No PCM range allocation,
// no ordered handoff and no per-chunk reopen. Progress is independent of
// the order workers finish; it represents total processed video duration.
fn scan_contiguous<F:FnMut(u64)>(path:&Path,h:&Header,workers:u32,mut progress:F)->Result<(u64,i16,i16)>{
    let processed=AtomicU64::new(0);
    std::thread::scope(|scope|->Result<_>{
        let (tx,rx)=std::sync::mpsc::channel::<std::result::Result<(i16,i16),String>>();
        let mut jobs=Vec::new();
        for index in 0..workers {
            // Balanced exact partition, no gaps/overlaps. STREAMINFO is 36 bits.
            let start=h.samples*u64::from(index)/u64::from(workers);
            let end=h.samples*u64::from(index+1)/u64::from(workers);
            let tx=tx.clone();
            let counter=&processed;
            jobs.push(scope.spawn(move || {
                let r=decode_range_progress(path,h,start,end,RangeMode::Peaks{md5:false},Some(counter))
                    .map(|r|(r.min,r.max)).map_err(|e|e.to_string());
                let _=tx.send(r);
            }));
        }
        drop(tx);
        let mut lo=0i16;let mut hi=0i16;
        let mut reported=0u64;let mut completed=0u32;
        let mut error=None;
        while completed<workers {
            match rx.recv_timeout(Duration::from_millis(200)){
                Ok(Ok((a,b)))=>{lo=lo.min(a);hi=hi.max(b);completed+=1;}
                Ok(Err(e))=>{if error.is_none(){error=Some(e);}completed+=1;}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>{}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)=>break,
            }
            let now=processed.load(Ordering::Relaxed);
            if now>reported{progress(now-reported);reported=now;}
        }
        for job in jobs{job.join().map_err(|_|fail("Peak worker panicked"))?;}
        let now=processed.load(Ordering::Relaxed);
        if now>reported{progress(now-reported);}
        if let Some(e)=error{return Err(fail(&e))}
        if completed!=workers||now!=h.samples{return Err(fail("Contiguous peak scan sample count mismatch"))}
        Ok((now*h.channels as u64,lo,hi))
    })
}

pub(super) fn scan_peaks<F:FnMut(u64)>(
    path:&Path,h:&Header,requested:u32,verify_md5:bool,mut progress:F,
)->Result<(u64,i16,i16)> {
    let workers=peak_workers(h,requested);
    let mut lo=0i16;
    let mut hi=0i16;
    if workers==1 {
        let count=decode(path,h.channels,|pcm,frames|{
            let (a,b)=peak_pair(pcm);lo=lo.min(a as i16);hi=hi.max(b as i16);
            progress(frames as u64);
            Ok(())
        })?;
        return Ok((count,lo,hi))
    }
    if !verify_md5{return scan_contiguous(path,h,workers,progress)}
    let expected_md5=&h.metadata[0].1[18..34];
    let check_md5=verify_md5&&expected_md5.iter().any(|&b|b!=0);
    let mut md5=Md5::new();
    let mut count=0u64;
    ordered_ranges(path,h,workers,peak_range_frames(h.channels),RangeMode::Peaks{md5:check_md5},|range,frames|{
        lo=lo.min(range.min);
        hi=hi.max(range.max);
        if check_md5{update_md5(&mut md5,&range.packed);}
        count+=frames*h.channels as u64;
        progress(frames);
        Ok(())
    })?;
    if count!=h.samples*h.channels as u64{return Err(fail("Peak scan sample count mismatch"))}
    if check_md5 && &md5.finalize()[..]!=expected_md5{return Err(fail("Peak scan full-stream MD5 mismatch"))}
    Ok((count,lo,hi))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_md5_bytes_match_scalar(){
        let pcm:Vec<i32>=(0..65_536).map(|i|i-32768).collect();
        for n in [0,1,15,16,17,31,32,33,65_535,65_536]{
            let mut packed=vec![123i16.to_le()];
            append_packed(&mut packed,&pcm[..n]);
            let expected:Vec<i16>=std::iter::once(123i16.to_le()).chain(pcm[..n].iter().map(|&x|(x as i16).to_le())).collect();
            assert_eq!(packed,expected);
        }
    }
    #[test]
    fn peak_simd_matches_scalar(){
        let pcm:Vec<i32>=(0..100_111).map(|i|(((i as i64*7919)%65536) as i32)-32768).collect();
        for len in [0,1,7,31,32,33,63,64,1000,100_111]{
            assert_eq!(peak_pair(&pcm[..len]),peak_scalar(&pcm[..len]));
        }
        let mut p=vec![7;103];p[101]=-32768;p[102]=32767;
        assert_eq!(peak_pair(&p),(-32768,32767));
    }
    #[test]
    fn unaligned_stereo_ranges_and_full_md5() {
        let dir=env::temp_dir().join(format!("rf-parallel-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let temp=Temp(dir);
        let path=temp.0.join("stereo.flac");
        let frames=600_123u64;
        let pcm:Vec<i32>=(0..frames*2).map(|i|((i.wrapping_mul(7919)%65536) as i32)-32768).collect();
        let mut e=Encoder::new(&path,40000,2,frames,4).unwrap();
        e.write(&pcm,frames as u32).unwrap();
        e.finish().unwrap();
        let h=header(&path).unwrap();
        assert_eq!(worker_count(&h,4),4);
        let mut got=Vec::new();
        assert_eq!(decode_ordered(&path,&h,4,|p,_|{got.extend_from_slice(p);Ok(())}).unwrap(),frames*2);
        assert_eq!(got,pcm);
        let expected=(frames*2,*pcm.iter().min().unwrap() as i16,*pcm.iter().max().unwrap() as i16);
        assert_eq!(scan_peaks(&path,&h,4,true,|_|{}).unwrap(),expected);
        assert_eq!(scan_peaks(&path,&h,1,true,|_|{}).unwrap(),expected);
        for threads in [2,3,4,7,16]{
            let mut progress=0;
            assert_eq!(scan_peaks(&path,&h,threads,false,|n|progress+=n).unwrap(),expected);
            assert_eq!(progress,frames);
        }
        let table=quantization_table(1.7,6);
        let mut transformed=Vec::new();
        decode_prepared(&path,&h,4,Some(&table),None,|p,_|{transformed.extend(p);Ok(())}).unwrap();
        assert_eq!(transformed,pcm.iter().map(|&x|table[x as u16 as usize]).collect::<Vec<_>>());
        assert!(decode_prepared(&path,&h,4,None,Some(1023),|_,_|Ok(())).is_err());
        // Verify a valid quantized stereo file with independent full hashes.
        let quantized=temp.0.join("quantized.flac");
        let mut e=Encoder::new(&quantized,40000,2,frames,4).unwrap();
        e.write(&transformed,frames as u32).unwrap();
        e.finish().unwrap();
        let qh=header(&quantized).unwrap();
        let mut actual=blake3::Hasher::new();
        let (n,t)=verify_ordered(&quantized,&qh,4,1023,|p,_|{hash_pcm(&mut actual,&p);Ok(())}).unwrap();
        assert_eq!(n,frames*2);assert!(t.is_some());
        let mut expected_hash=blake3::Hasher::new();
        hash_pcm(&mut expected_hash,&transformed);
        assert_eq!(actual.finalize(),expected_hash.finalize());
        assert!(verify_ordered(&path,&h,4,1023,|_,_|Ok(())).is_err());
        let mut qbad=qh;
        qbad.metadata[0].1[18]^=1;
        assert!(verify_ordered(&quantized,&qbad,4,1023,|_,_|Ok(())).is_err());
        let mut bad=h;
        bad.metadata[0].1[18]^=1;
        assert!(decode_ordered(&path,&bad,4,|_,_|Ok(())).is_err());
        assert!(scan_peaks(&path,&bad,4,true,|_|{}).is_err());
        assert!(scan_peaks(&path,&bad,4,false,|_|{}).is_ok());
        assert!(decode_prepared(&path,&bad,4,Some(&table),None,|_,_|Ok(())).is_err());
    }
}
