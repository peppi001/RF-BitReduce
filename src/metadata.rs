//! Reserve a header region during encoding, then update it in place.
use super::*;
use std::io::Seek;

const MAX_BLOCK:usize=0xFF_FFFF;

pub(super) fn desired(original:&Header,gain:f64,bits:u32,frames:u64)->Result<Vec<(u8,Vec<u8>)>>{
    let mut blocks=Vec::new();
    let mut has_comments=false;
    for (kind,data) in &original.metadata[1..] {
        match kind {
            0|3=>{}, // STREAMINFO is regenerated; old seek offsets are invalid.
            4=>{
                if has_comments{return Err(fail("Multiple comment blocks"))}
                blocks.push((4,long_stream::output_comments(Some(data),gain,bits,frames)?));
                has_comments=true;
            }
            _=>blocks.push((*kind,data.clone())),
        }
    }
    if !has_comments {blocks.push((4,long_stream::output_comments(None,gain,bits,frames)?));}
    Ok(blocks)
}

fn serialized_len(blocks:&[(u8,Vec<u8>)])->Result<usize>{
    blocks.iter().try_fold(0usize,|sum,(_,data)|{
        if data.len()>MAX_BLOCK{return Err(fail("FLAC metadata block too large"))}
        sum.checked_add(4+data.len()).ok_or_else(||fail("Metadata size overflow"))
    })
}

fn padding_lengths(mut bytes:usize)->Result<Vec<usize>>{
    let mut lengths=Vec::new();
    while bytes!=0 {
        if bytes<4{return Err(fail("Insufficient space for FLAC padding header"))}
        let mut total=bytes.min(MAX_BLOCK+4);
        let remainder=bytes-total;
        if (1..=3).contains(&remainder){total-=4-remainder;}
        lengths.push(total-4);
        bytes-=total;
    }
    Ok(lengths)
}

pub(super) struct Reservation(Vec<*mut flac::FLAC__StreamMetadata>);
impl Drop for Reservation {
    fn drop(&mut self){
        for &p in &self.0 {unsafe{flac::FLAC__metadata_object_delete(p);}}
    }
}
impl Reservation {
    pub(super) fn new(blocks:&[(u8,Vec<u8>)])->Result<Self>{
        let size=serialized_len(blocks)?.checked_add(64).ok_or_else(||fail("Metadata reservation overflow"))?;
        let mut reservation=Self(Vec::new());
        for len in padding_lengths(size)? {
            let p=unsafe{flac::FLAC__metadata_object_new(flac::FLAC__METADATA_TYPE_PADDING)};
            if p.is_null(){return Err(fail("Could not allocate FLAC padding"))}
            unsafe{(*p).length=len as u32;}
            reservation.0.push(p);
        }
        Ok(reservation)
    }
    pub(super) fn attach(&mut self,encoder:&Encoder)->Result<()>{
        if unsafe{flac::FLAC__stream_encoder_set_metadata(encoder.0,self.0.as_mut_ptr(),self.0.len() as u32)}==0 {
            return Err(fail("Could not reserve FLAC metadata"));
        }
        Ok(())
    }
}

pub(super) fn rewrite(path:&Path,original:&Header,desired:&[(u8,Vec<u8>)],frames:u64)->Result<()>{
    let new=header(path)?;
    // Native FLAC STREAMINFO has a 36-bit total-sample field. Unknown or
    // oversized counts are allowed only as zero; verification checks PCM count.
    let stream_samples=if frames<=0xfffffffff{frames}else{0};
    if (new.rate,new.channels,new.bits,new.samples)!=(original.rate,original.channels,original.bits,stream_samples)
        || (original.samples!=0 && original.samples!=frames) {
        return Err(fail("Output STREAMINFO mismatch"));
    }
    let region=serialized_len(&new.metadata)?;
    let used=38usize.checked_add(serialized_len(desired)?).ok_or_else(||fail("Metadata size overflow"))?;
    let spare=region.checked_sub(used).ok_or_else(||fail("Reserved metadata region too small"))?;
    let padding=padding_lengths(spare)?;
    let offset=4+region;
    let before=fs::metadata(path)?.len();
    let mut progress=Progress::new("[3/4] Updating FLAC metadata", "B", Some(offset as u64));
    let mut file=File::options().write(true).open(path)?;
    file.write_all(b"fLaC")?;
    block(&mut file,0,&new.metadata[0].1,desired.is_empty()&&padding.is_empty())?;
    for (i,(kind,data)) in desired.iter().enumerate(){
        block(&mut file,*kind,data,i+1==desired.len()&&padding.is_empty())?;
    }
    for (i,&len) in padding.iter().enumerate(){
        block(&mut file,1,&vec![0;len],i+1==padding.len())?;
    }
    if file.stream_position()?!=offset as u64{return Err(fail("FLAC metadata changed audio offset"))}
    file.flush()?;
    drop(file);
    if fs::metadata(path)?.len()!=before{return Err(fail("FLAC metadata changed file size"))}
    let updated=header(path)?;
    if serialized_len(&updated.metadata)?!=region || updated.metadata[0].1!=new.metadata[0].1 {
        return Err(fail("FLAC metadata rewrite validation failed"));
    }
    if updated.metadata[1..1+desired.len()]!=desired[..] {
        return Err(fail("FLAC metadata content mismatch"));
    }
    progress.advance(offset as u64);
    progress.finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn padding_exact_boundaries(){
        for n in [0,4,5,MAX_BLOCK+4,MAX_BLOCK+5,MAX_BLOCK+6,MAX_BLOCK+7,MAX_BLOCK+8] {
            let p=padding_lengths(n).unwrap();
            assert_eq!(p.iter().map(|x|x+4).sum::<usize>(),n);
            assert!(p.iter().all(|&x|x<=MAX_BLOCK));
        }
    }
}
