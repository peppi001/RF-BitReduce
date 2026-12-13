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
// Some RF captures scale both the sample rate and the STREAMINFO sample
// count by 1000. Require independent RF-rate metadata (or a full-count tag)
// and exact integer agreement with the actual frame count.
fn scaled_count(raw:u64,actual:u64,tag:Option<u64>,scaled_rate:bool)->bool{
    raw!=0 && actual>raw && actual/1000==raw && (scaled_rate||tag==Some(actual))
}
fn resolve(raw:u64,tag:Option<u64>,tail:u64,scaled_rate:bool)->Result<u64>{
    if tail>MAX_FRAMES{return Err(fail("FLAC frame count exceeds native fixed-block numbering limit"))}
    if tail!=0{
        // A genuine overflow wraps modulo 2^36. Zero is the standard
        // unknown-length value. A noncongruent short declaration is not
        // silently accepted as a valid complete short recording.
        if raw==0 || raw==tail || scaled_count(raw,tail,tag,scaled_rate) || (tail>MASK&&(tail&MASK==raw||tag==Some(tail))){
            return Ok(tail)
        }
        return Err(fail(&format!("FLAC STREAMINFO declares {raw} samples but the last frame ends at {tail}")));
    }
    // A very small stream may not yield a usable tail probe. A consistent
    // 64-bit RF tag is a seek hint only: all passes verify the full count.
    if let Some(tag)=tag{
        if (tag>MASK && (raw==0||tag&MASK==raw)) || scaled_count(raw,tag,Some(tag),scaled_rate){return Ok(tag)}
    }
    Ok(raw)
}
pub(super) fn resolved_header(path:&Path,verbose:bool)->Result<Header>{
    let mut h=header(path)?;
    let raw=h.samples;
    let tag=tagged_count(&h);
    let tail=tail_count(path)?;
    let scaled_rate=tagged_rf_rate(&h).is_some_and(|rate|
        (rate-f64::from(h.rate)*1000.0).abs()<0.5);
    h.samples=resolve(raw,tag,tail,scaled_rate)?;
    if verbose&&h.samples!=raw{
        eprintln!("FLAC length recovered: STREAMINFO {raw}; actual sample count {} ({})",
            h.samples,if tail==0{"RF_TOTAL_SAMPLES hint; full decode required"}
            else if scaled_count(raw,h.samples,tag,scaled_rate){"scaled RF STREAMINFO; confirmed by last frame"}
            else{"last frame"});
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
    // For ordinary files retain comments byte-for-byte; if an existing RF
    // count is wrong, correct it even when the real length fits STREAMINFO.
    let mut has_count=false;
    let mut wrong_count=false;
    let mut p=0;
    let vendor=read_item(&encoded,&mut p).ok_or_else(||fail("Invalid comment vendor"))?;
    let count=read_u32(&encoded,&mut p).ok_or_else(||fail("Invalid comment count"))?;
    let mut items=Vec::new();
    for _ in 0..count{
        let item=read_item(&encoded,&mut p).ok_or_else(||fail("Invalid comment item"))?;
        if item.split(|b|*b==b'=').next().unwrap_or(&[]).eq_ignore_ascii_case(b"RF_TOTAL_SAMPLES"){
            if has_count{wrong_count=true}
            has_count=true;
            let value=std::str::from_utf8(item).ok().and_then(|s|s.split_once('=')).and_then(|(_,v)|v.trim().parse::<u64>().ok());
            if value!=Some(frames){wrong_count=true}
        }else{items.push(item);}
    }
    if frames<=MASK&&!wrong_count{return Ok(encoded)}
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
        assert_eq!(resolve(62_720_000,Some(actual),actual,false).unwrap(),actual);
        assert_eq!(resolve(62_720_000,None,actual,false).unwrap(),actual);
        assert_eq!(resolve(0,None,actual,false).unwrap(),actual);
        assert_eq!(resolve(62_720_000,Some(actual),0,false).unwrap(),actual);
        assert!(resolve(100,None,99,false).is_err());
        assert_eq!(resolve(100,None,100,false).unwrap(),100);
        let data=output_comments(None,2.0,6,actual).unwrap();
        assert!(data.windows(format!("RF_TOTAL_SAMPLES={actual}").len()).any(|x|x==format!("RF_TOTAL_SAMPLES={actual}").as_bytes()));
    }
    #[test]
    fn scaled_rf_length_rules(){
        let actual=62_725_816_320u64;
        assert_eq!(resolve(62_725_816,None,actual,true).unwrap(),actual);
        assert_eq!(resolve(62_725_816,Some(actual),actual,false).unwrap(),actual);
        assert!(resolve(62_725_816,None,actual,false).is_err());
        assert!(resolve(62_725_815,None,actual,true).is_err());
        assert_eq!(resolve(62_725_816,Some(actual),0,true).unwrap(),actual);
    }

    #[test]
    fn scaled_streaminfo_length_keeps_parallel_decode(){
        let dir=env::temp_dir().join(format!("rf-scaled-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir).unwrap();
        let temp=Temp(dir);
        let encoded=temp.0.join("encoded.flac");
        let input=temp.0.join("scaled.flac");
        let output=temp.0.join("output.flac");
        let frames=1_200_123u64;
        let pcm:Vec<i32>=(0..frames).map(|i|((i*7919%24576) as i32)-12288).collect();
        let mut e=Encoder::new(&encoded,40000,1,frames,4).unwrap();
        e.write(&pcm,frames as u32).unwrap();
        e.finish().unwrap();
        let h=header(&encoded).unwrap();
        let mut stream=h.metadata[0].1.clone();
        let raw=u64::from_be_bytes(stream[10..18].try_into().unwrap());
        stream[10..18].copy_from_slice(&((raw&!MASK)|(frames/1000)).to_be_bytes());
        let mut tags=Vec::new();
        let vendor=b"MISRC fixture";
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        let values=["RF_SAMPLE_RATE=40000000","RF_TOTAL_SAMPLES=1200"];
        tags.extend_from_slice(&(values.len() as u32).to_le_bytes());
        for v in values{tags.extend_from_slice(&(v.len() as u32).to_le_bytes());tags.extend_from_slice(v.as_bytes());}
        let mut reader=BufReader::new(File::open(&encoded).unwrap());
        use std::io::{Seek,SeekFrom};
        reader.seek(SeekFrom::Start(4+h.metadata.iter().map(|b|4+b.1.len() as u64).sum::<u64>())).unwrap();
        let mut writer=BufWriter::new(File::create(&input).unwrap());
        writer.write_all(b"fLaC").unwrap();
        block(&mut writer,0,&stream,false).unwrap();
        block(&mut writer,4,&tags,true).unwrap();
        io::copy(&mut reader,&mut writer).unwrap();
        writer.flush().unwrap();
        drop(writer);
        let original=fs::read(&input).unwrap();
        assert_eq!(header(&input).unwrap().samples,1200);
        let h=resolved_header(&input,false).unwrap();
        assert_eq!(h.samples,frames);
        assert_eq!(parallel::worker_count(&h,4),4);
        let mut decoded=Vec::new();
        assert_eq!(parallel::decode_prepared(&input,&h,4,None,None,|p,_|{decoded.extend_from_slice(&p);Ok(())}).unwrap(),frames);
        assert_eq!(decoded,pcm);
        run_args(vec![input.clone().into_os_string(),output.clone().into_os_string(),"--threads".into(),"4".into(),"--decode-threads".into(),"4".into(),"--scan-threads".into(),"4".into(),"--verify-threads".into(),"4".into()].into_iter()).unwrap();
        let out=header(&output).unwrap();
        assert_eq!(out.samples,frames);
        assert_eq!(tagged_count(&out),Some(frames));
        assert_eq!(fs::read(&input).unwrap(),original);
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
        let h=resolved_header(&input,false).unwrap();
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
