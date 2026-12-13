//! Bounded parallel decoding of disjoint, ordered native FLAC sample ranges.
use super::*;
use md5::{Digest, Md5};

// Limit each worker to 32 MiB of decoded PCM (less for the test fixtures).
#[cfg(not(test))]
const RANGE_SAMPLES: usize = 8 * 1024 * 1024;
#[cfg(test)]
const RANGE_SAMPLES: usize = 262_147;

fn range_frames(channels: u32) -> u64 {
    (RANGE_SAMPLES / channels as usize).max(1) as u64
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
enum RangeMode { Pcm, Peaks { md5: bool } }

struct RangeContext {
    rate: u32,
    channels: u32,
    next: u64,
    end: u64,
    last: bool,
    data: RangeData,
    mode: RangeMode,
    error: Option<String>,
}

unsafe extern "C" fn write_range(
    _: *const flac::FLAC__StreamDecoder,
    frame: *const flac::FLAC__Frame,
    planes: *const *const i32,
    user: *mut c_void,
) -> flac::FLAC__StreamDecoderWriteStatus {
    let c = &mut *user.cast::<RangeContext>();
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
            RangeMode::Pcm => {
                if channels == 1 {
                    c.data.pcm.extend_from_slice(std::slice::from_raw_parts(planes[0], n));
                } else {
                    for i in 0..n {
                        for &plane in planes { c.data.pcm.push(*plane.add(i)); }
                    }
                }
            }
            RangeMode::Peaks { md5 } => {
                // Reduce peaks on the decoder worker. No i32 PCM copy or
                // serial sample-by-sample peak search in the caller.
                for &plane in planes {
                    let samples=std::slice::from_raw_parts(plane,n);
                    let mut lo=i32::from(c.data.min);
                    let mut hi=i32::from(c.data.max);
                    for &x in samples {
                        lo=lo.min(x);
                        hi=hi.max(x);
                    }
                    c.data.min=lo as i16;
                    c.data.max=hi as i16;
                }
                // Prepare the original FLAC MD5 byte stream on each worker;
                // only the ordered digest update itself must remain serial.
                if md5 {
                    if channels==1 {
                        c.data.packed.extend(std::slice::from_raw_parts(planes[0],n).iter().map(|&x|(x as i16).to_le()));
                    } else {
                        for i in 0..n {
                            for &plane in planes {c.data.packed.push((*plane.add(i) as i16).to_le());}
                        }
                    }
                }
            }
        }
        c.next += n as u64;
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
    (*user.cast::<RangeContext>()).error = Some(format!("FLAC range decoder error: {status:?}"));
}

fn decode_range(path: &Path, h: &Header, start: u64, end: u64, mode: RangeMode) -> Result<RangeData> {
    let name = path_cstr(path)?;
    let expected = usize::try_from((end-start).checked_mul(h.channels as u64).ok_or_else(||fail("Range size overflow"))?)?;
    let mut data=RangeData{pcm:Vec::new(),packed:Vec::new(),min:0,max:0};
    match mode {
        RangeMode::Pcm => data.pcm.try_reserve_exact(expected).map_err(|_|fail("Could not allocate FLAC range buffer"))?,
        RangeMode::Peaks { md5:true } => data.packed.try_reserve_exact(expected).map_err(|_|fail("Could not allocate peak MD5 buffer"))?,
        RangeMode::Peaks { md5:false } => {}
    }
    let mut context = RangeContext {
        rate:h.rate, channels:h.channels, next:start, end, last:end==h.samples, data, mode, error:None,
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
            (&mut context as *mut RangeContext).cast());
        if status!=flac::FLAC__STREAM_DECODER_INIT_STATUS_OK {
            return Err(fail(&format!("Range decoder initialization failed: {status:?}")));
        }
        if flac::FLAC__stream_decoder_process_until_end_of_metadata(decoder.0)==0 {
            return Err(fail("Could not read FLAC range metadata"));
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
            RangeMode::Pcm=>context.data.pcm.len()==expected,
            RangeMode::Peaks {md5:true}=>context.data.packed.len()==expected,
            RangeMode::Peaks {md5:false}=>true,
        };
        if ok==0 || context.next!=end || !complete {
            return Err(fail(&format!("Incomplete FLAC range {start}..{end}")));
        }
    }
    Ok(context.data)
}

pub(super) fn decode_ordered<F:FnMut(&[i32],u32)->Result<()>>(
    path:&Path, h:&Header, requested:u32, mut callback:F,
)->Result<u64>{
    let workers=worker_count(h,requested);
    if workers==1 { return decode(path,h.channels,callback); }
    let expected_md5:&[u8]=&h.metadata[0].1[18..34];
    let check_md5=expected_md5.iter().any(|&b|b!=0);
    let mut md5=Md5::new();
    let mut bytes=Vec::new();
    let chunk=range_frames(h.channels);
    let mut start=0u64;
    let mut count=0u64;
    let channels=h.channels as usize;
    // Process waves of disjoint ranges. At most one range buffer per worker
    // is outstanding. Workers decode concurrently; the caller sees PCM
    // strictly in file order, regardless of completion order.
    while start<h.samples {
        std::thread::scope(|scope|->Result<()>{
            let mut jobs=Vec::new();
            for _ in 0..workers {
                if start>=h.samples {break}
                let begin=start;
                let end=begin.saturating_add(chunk).min(h.samples);
                start=end;
                jobs.push(scope.spawn(move ||decode_range(path,h,begin,end,RangeMode::Pcm).map_err(|e|e.to_string())));
            }
            // Smaller ordered batches limit MD5 scratch and allow the
            // conversion pipeline to feed the encoder before a wave finishes.
            for job in jobs {
                let pcm=job.join().map_err(|_|fail("FLAC range worker panicked"))?.map_err(|e|fail(&e))?.pcm;
                for part in pcm.chunks(1_048_576*channels) {
                    if check_md5 {
                        bytes.clear();
                        bytes.reserve(part.len()*2);
                        for &x in part {bytes.extend_from_slice(&(x as i16).to_le_bytes());}
                        md5.update(&bytes);
                    }
                    callback(part,(part.len()/channels) as u32)?;
                    count+=part.len() as u64;
                }
            }
            Ok(())
        })?;
    }
    if count!=h.samples*h.channels as u64 {return Err(fail("Parallel FLAC sample count mismatch"))}
    if check_md5 && &md5.finalize()[..]!=expected_md5 {
        return Err(fail("Parallel FLAC full-stream MD5 mismatch"));
    }
    Ok(count)
}

// A peak-only worker can use twice the previous sample range while retaining
// the same 32 MiB memory bound (packed i16 instead of decoded i32).
fn peak_range_frames(channels:u32)->u64 {
    range_frames(channels)*2
}

pub(super) fn peak_workers(h:&Header,requested:u32)->u32 {
    if h.samples==0 || h.channels==0{return 1}
    let ranges=1+(h.samples-1)/peak_range_frames(h.channels);
    requested.max(1).min(ranges.min(u32::MAX as u64) as u32)
}

pub(super) fn scan_peaks<F:FnMut(u64)>(
    path:&Path,h:&Header,requested:u32,mut progress:F,
)->Result<(u64,i16,i16)> {
    let workers=peak_workers(h,requested);
    let mut lo=0i16;
    let mut hi=0i16;
    if workers==1 {
        let count=decode(path,h.channels,|pcm,frames|{
            for &x in pcm {lo=lo.min(x as i16);hi=hi.max(x as i16);}
            progress(frames as u64);
            Ok(())
        })?;
        return Ok((count,lo,hi))
    }
    let expected_md5=&h.metadata[0].1[18..34];
    let check_md5=expected_md5.iter().any(|&b|b!=0);
    let mut md5=Md5::new();
    let chunk=peak_range_frames(h.channels);
    let mut start=0u64;
    let mut count=0u64;
    while start<h.samples {
        std::thread::scope(|scope|->Result<()>{
            let mut jobs=Vec::new();
            for _ in 0..workers {
                if start>=h.samples{break}
                let begin=start;
                let end=begin.saturating_add(chunk).min(h.samples);
                start=end;
                jobs.push((end-begin,scope.spawn(move ||decode_range(path,h,begin,end,RangeMode::Peaks{md5:check_md5}).map_err(|e|e.to_string()))));
            }
            for (frames,job) in jobs {
                let range=job.join().map_err(|_|fail("Peak worker panicked"))?.map_err(|e|fail(&e))?;
                lo=lo.min(range.min);
                hi=hi.max(range.max);
                if check_md5 {
                    // Packed i16 values were explicitly converted to LE by
                    // the worker. i16 has no padding; all bytes are initialized.
                    let bytes=unsafe{std::slice::from_raw_parts(range.packed.as_ptr().cast::<u8>(),std::mem::size_of_val(range.packed.as_slice()))};
                    md5.update(bytes);
                }
                count+=frames*h.channels as u64;
                progress(frames);
            }
            Ok(())
        })?;
    }
    if count!=h.samples*h.channels as u64{return Err(fail("Peak scan sample count mismatch"))}
    if check_md5 && &md5.finalize()[..]!=expected_md5{return Err(fail("Peak scan full-stream MD5 mismatch"))}
    Ok((count,lo,hi))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(scan_peaks(&path,&h,4,|_|{}).unwrap(),expected);
        assert_eq!(scan_peaks(&path,&h,1,|_|{}).unwrap(),expected);
        let mut bad=h;
        bad.metadata[0].1[18]^=1;
        assert!(decode_ordered(&path,&bad,4,|_,_|Ok(())).is_err());
        assert!(scan_peaks(&path,&bad,4,|_|{}).is_err());
    }
}
