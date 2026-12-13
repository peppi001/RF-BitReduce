//! Recover full native FLAC lengths without relying on a 36-bit field.
use super::*;

pub(super) const MASK:u64=(1u64<<36)-1;
// Fixed-block frame numbers are at most 31 bits; blocks at most 65535.
const MAX_FRAMES:u64=(1u64<<31)*65535;

extern "C" {
    pub(super) fn rf_bitreduce_set_total_samples(decoder:*mut flac::FLAC__StreamDecoder,samples:u64)->flac::FLAC__bool;
}

fn read_u32(data:&[u8],pos:&mut usize)->Option<usize>{
    let end=pos.checked_add(4)?;
    let n=u32::from_le_bytes(data.get(*pos..end)?.try_into().ok()?) as usize;
    *pos=end;Some(n)
}
fn read_item<'a>(data:&'a [u8],pos:&mut usize)->Option<&'a [u8]>{
    let n=read_u32(data,pos)?;
    let end=pos.checked_add(n)?;
    let item=data.get(*pos..end)?;
    *pos=end;Some(item)
}
fn tagged_count(h:&Header)->Option<u64>{
    let mut found=None;
    for (_,data) in h.metadata.iter().filter(|(kind,_)|*kind==4){
        let mut p=0;
        read_item(data,&mut p)?;
        let n=read_u32(data,&mut p)?;
        for _ in 0..n{
            let entry=read_item(data,&mut p)?;
            if let Some((key,value))=std::str::from_utf8(entry).ok().and_then(|s|s.split_once('=')){
                if key.eq_ignore_ascii_case("RF_TOTAL_SAMPLES"){
                    let value=value.trim().parse::<u64>().ok().filter(|&n|n>0&&n<=MAX_FRAMES)?;
                    if found.is_some_and(|n|n!=value){return None}
                    found=Some(value);
                }
            }
        }
    }
    found
}

// Tail probing may encounter lost sync while searching backwards. The full
// decode still checks every frame, CRC, sequence, count and available MD5.
unsafe extern "C" fn probe_error(_: *const flac::FLAC__StreamDecoder,_:flac::FLAC__StreamDecoderErrorStatus,_:*mut c_void){}
unsafe extern "C" fn probe_write(_: *const flac::FLAC__StreamDecoder,_:*const flac::FLAC__Frame,_:*const *const i32,_:*mut c_void)->flac::FLAC__StreamDecoderWriteStatus{
    flac::FLAC__STREAM_DECODER_WRITE_STATUS_CONTINUE
}
fn tail_count(path:&Path)->Result<u64>{
    let name=path_cstr(path)?;
    unsafe {
        let d=Decoder(flac::FLAC__stream_decoder_new());
        if d.0.is_null(){return Err(fail("Could not allocate FLAC length probe"))}
        let status=flac::FLAC__stream_decoder_init_file(d.0,name.as_ptr(),Some(probe_write),None,Some(probe_error),std::ptr::null_mut());
        if status!=flac::FLAC__STREAM_DECODER_INIT_STATUS_OK{return Err(fail("Could not open FLAC length probe"))}
        if flac::FLAC__stream_decoder_process_until_end_of_metadata(d.0)==0{return Err(fail("Could not read FLAC length probe metadata"))}
        let count=flac::FLAC__stream_decoder_find_total_samples(d.0);
        let _=flac::FLAC__stream_decoder_finish(d.0);
        Ok(count)
    }
}
fn resolve(raw:u64,tag:Option<u64>,tail:u64)->Result<u64>{
    if tail>MAX_FRAMES{return Err(fail("FLAC frame count exceeds native fixed-block numbering limit"))}
    if tail!=0{
        // A genuine overflow wraps modulo 2^36. Zero is the standard
        // unknown-length value. A noncongruent short declaration is not
        // silently accepted as a valid complete short recording.
        if raw==0 || raw==tail || (tail>MASK&&(tail&MASK==raw||tag==Some(tail))){
            return Ok(tail)
        }
        return Err(fail(&format!("FLAC STREAMINFO declares {raw} samples but the last frame ends at {tail}")));
    }
    // A very small stream may not yield a usable tail probe. A consistent
    // 64-bit RF tag is a seek hint only: all passes verify the full count.
    if let Some(tag)=tag{
        if tag>MASK && (raw==0||tag&MASK==raw){return Ok(tag)}
    }
    Ok(raw)
}
pub(super) fn resolved_header(path:&Path)->Result<Header>{
    let mut h=header(path)?;
    let raw=h.samples;
    let tag=tagged_count(&h);
    let tail=tail_count(path)?;
    h.samples=resolve(raw,tag,tail)?;
    if h.samples!=raw{
        eprintln!("FLAC length recovered: STREAMINFO {raw}; actual sample count {} ({})",
            h.samples,if tail!=0{"last frame"}else{"RF_TOTAL_SAMPLES hint; full decode required"});
    }
    if tag.is_some_and(|n|n!=h.samples)&&h.samples!=0{
        eprintln!("Warning: RF_TOTAL_SAMPLES differs from recovered frame count");
    }
    Ok(h)
}

// Keep all other original comments; long files need a correct 64-bit count
// outside STREAMINFO, which must be zero when the value cannot fit.
pub(super) fn output_comments(data:Option<&[u8]>,gain:f64,bits:u32,frames:u64)->Result<Vec<u8>>{
    let encoded=comments(data,gain,bits)?;
    if frames<=MASK{return Ok(encoded)}
    let mut p=0;
    let vendor=read_item(&encoded,&mut p).ok_or_else(||fail("Invalid comment vendor"))?;
    let count=read_u32(&encoded,&mut p).ok_or_else(||fail("Invalid comment count"))?;
    let mut items=Vec::new();
    for _ in 0..count{
        let item=read_item(&encoded,&mut p).ok_or_else(||fail("Invalid comment item"))?;
        if !item.split(|b|*b==b'=').next().unwrap_or(&[]).eq_ignore_ascii_case(b"RF_TOTAL_SAMPLES"){items.push(item);}
    }
    let full=format!("RF_TOTAL_SAMPLES={frames}");
    items.push(full.as_bytes());
    let mut out=Vec::with_capacity(encoded.len()+full.len()+4);
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items{
        out.extend_from_slice(&(item.len() as u32).to_le_bytes());
        out.extend_from_slice(item);
    }
    Ok(out)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn count_overflow_rules(){
        let actual=(1u64<<36)+62_720_000;
        assert_eq!(resolve(62_720_000,Some(actual),actual).unwrap(),actual);
        assert_eq!(resolve(62_720_000,None,actual).unwrap(),actual);
        assert_eq!(resolve(0,None,actual).unwrap(),actual);
        assert_eq!(resolve(62_720_000,Some(actual),0).unwrap(),actual);
        assert!(resolve(100,None,99).is_err());
        assert_eq!(resolve(100,None,100).unwrap(),100);
        let data=output_comments(None,2.0,6,actual).unwrap();
        assert!(data.windows(format!("RF_TOTAL_SAMPLES={actual}").len()).any(|x|x==format!("RF_TOTAL_SAMPLES={actual}").as_bytes()));
    }
    #[test]
    fn unknown_streaminfo_length_keeps_parallel_decode(){
        let dir=env::temp_dir().join(format!("rf-long-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let temp=Temp(dir);
        let input=temp.0.join("unknown.flac");
        let output=temp.0.join("output.flac");
        let frames=1_200_123u64;
        let pcm:Vec<i32>=(0..frames).map(|i|((i*7919%24576) as i32)-12288).collect();
        let mut e=Encoder::new(&input,40000,1,frames,4).unwrap();
        e.write(&pcm,frames as u32).unwrap();
        e.finish().unwrap();
        // Clear only the on-disk 36-bit count, retaining full source MD5.
        let mut bytes=fs::read(&input).unwrap();
        bytes[21]&=0xf0;
        bytes[22..26].fill(0);
        fs::write(&input,&bytes).unwrap();
        assert_eq!(header(&input).unwrap().samples,0);
        let h=resolved_header(&input).unwrap();
        assert_eq!(h.samples,frames);
        assert_eq!(parallel::worker_count(&h,4),4);
        let mut decoded=Vec::new();
        assert_eq!(parallel::decode_prepared(&input,&h,4,None,None,|p,_|{decoded.extend_from_slice(&p);Ok(())}).unwrap(),frames);
        assert_eq!(decoded,pcm);
        run_args(vec![input.clone().into_os_string(),output.clone().into_os_string(),"--threads".into(),"4".into(),"--decode-threads".into(),"4".into(),"--scan-threads".into(),"4".into(),"--verify-threads".into(),"4".into()].into_iter()).unwrap();
        assert_eq!(header(&output).unwrap().samples,frames);
        assert_eq!(fs::read(&input).unwrap(),bytes);
    }
}
