use std::{env, fs::{self, File}, io::{self, Read, Write, BufReader, BufWriter}, path::{Path, PathBuf}, process::{Command, Stdio}};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn fail(s: &str) -> Box<dyn std::error::Error> { io::Error::new(io::ErrorKind::Other,s).into() }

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
fn flac()->PathBuf{
    if let Some(p)=env::var_os("RF_BITREDUCE_FLAC"){return p.into()}
    if let Ok(p)=env::current_exe(){let p=p.with_file_name(if cfg!(windows){"flac.exe"}else{"flac"});if p.is_file(){return p}}
    "flac".into()
}
fn decode<F:FnMut(i16)->Result<()>>(input:&Path,mut callback:F)->Result<u64>{
    let mut child=Command::new(flac()).args(["--silent","--decode","--stdout","--force-raw-format","--endian=little","--sign=signed","--"]).arg(input).stdout(Stdio::piped()).spawn()?;
    let result=(||->Result<u64>{
        let mut r=BufReader::with_capacity(1024*1024,child.stdout.take().unwrap());
        let mut buf=[0u8;65536]; let mut count=0; let mut carry=None;
        loop {
            let n=r.read(&mut buf)?; if n==0{break}
            let mut i=0;
            if let Some(lo)=carry.take(){callback(i16::from_le_bytes([lo,buf[0]]))?;count+=1;i=1;}
            while i+1<n{callback(i16::from_le_bytes([buf[i],buf[i+1]]))?;count+=1;i+=2;}
            if i<n{carry=Some(buf[i]);}
        }
        if carry.is_some(){return Err(fail("Incomplete PCM sample"))}
        Ok(count)
    })();
    if result.is_err(){let _=child.kill();}
    let status=child.wait()?;
    let count=result?;
    if !status.success(){return Err(fail("FLAC decoder failed"))}
    Ok(count)
}
fn quantize(x:i16,gain:f64,bits:u32)->i16{
    let step=(1i32<<(16-bits)) as f64;
    let lo=-(1i32<<(bits-1)); let hi=-lo-1;
    (( (x as f64*gain/step).round().clamp(lo as f64,hi as f64) as i32)*(step as i32)) as i16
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
    io::copy(&mut r,&mut w)?;w.flush()?;Ok(())
}
struct Temp(PathBuf);
impl Drop for Temp{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
fn run()->Result<()>{
    let mut args=env::args_os().skip(1);
    let input=match args.next(){Some(a) if a!="--help" && a!="-h"=>PathBuf::from(a),_=>{println!("Usage: rf-bitreduce INPUT.flac OUTPUT.flac [--bits 6] [--headroom 0.95]");return Ok(())}};
    let output=PathBuf::from(args.next().ok_or_else(||fail("Missing output path"))?);
    let mut bits=6u32;let mut headroom=0.95f64;
    while let Some(a)=args.next(){let v=args.next().ok_or_else(||fail("Missing option value"))?;let v=v.to_str().ok_or_else(||fail("Invalid option value"))?;match a.to_str(){Some("--bits")=>bits=v.parse()?,Some("--headroom")=>headroom=v.parse()?,_=>return Err(fail("Unknown option"))}}
    if !(2..=15).contains(&bits)|| !headroom.is_finite()||headroom<=0.0||headroom>1.0{return Err(fail("Invalid bits or headroom"))}
    if output.exists(){return Err(fail("Output already exists"))}
    let h=header(&input)?;
    if h.bits!=16{return Err(fail("Only 16-bit native FLAC input is supported in this release"))}
    // Validate comments before any expensive processing.
    comments(h.metadata.iter().find(|b|b.0==4).map(|b|b.1.as_slice()),1.0,bits)?;
    eprintln!("Pass 1/2: scanning signal peaks...");
    let mut min=0i16;let mut max=0i16;
    let count=decode(&input,|x|{min=min.min(x);max=max.max(x);Ok(())})?;
    if count==0||count%h.channels as u64!=0||(h.samples!=0&&count/h.channels as u64!=h.samples){return Err(fail("Input sample count mismatch"))}
    let step=(1i32<<(16-bits)) as f64;
    let positive=((1i32<<(bits-1))-1) as f64*step;
    let negative=(1i32<<(bits-1)) as f64*step;
    let gain=if min==0&&max==0{1.0}else{let p=if max>0{positive/max as f64}else{f64::INFINITY};let n=if min<0{negative/(-(min as f64))}else{f64::INFINITY};headroom*p.min(n)};
    eprintln!("Peak range: {min}..{max}; gain: {gain:.9}; effective bits: {bits}");
    let parent=output.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir=parent.join(format!(".rf-bitreduce-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
    fs::create_dir(&dir)?;let temp=Temp(dir);let encoded=temp.0.join("encoded.flac");let final_path=temp.0.join("final.flac");
    eprintln!("Pass 2/2: quantizing and encoding...");
    let mut child=Command::new(flac()).args(["--silent","-8","--verify","--force-raw-format","--endian=little","--sign=signed","--bps=16"]).arg(format!("--channels={}",h.channels)).arg(format!("--sample-rate={}",h.rate)).arg("--no-seektable").arg("-o").arg(&encoded).arg("-").stdin(Stdio::piped()).spawn()?;
    let processed=(||->Result<u64>{let mut w=BufWriter::with_capacity(1024*1024,child.stdin.take().unwrap());let n=decode(&input,|x|{w.write_all(&quantize(x,gain,bits).to_le_bytes())?;Ok(())})?;w.flush()?;Ok(n)})();
    if processed.is_err(){let _=child.kill();}
    let status=child.wait()?;
    if processed?!=count||!status.success(){return Err(fail("Encoding failed or input changed"))}
    merge_metadata(&encoded,&final_path,&h,gain,bits)?;
    if !Command::new(flac()).args(["--silent","--test","--"]).arg(&final_path).status()?.success(){return Err(fail("Output integrity verification failed"))}
    fs::hard_link(&final_path,&output)?;
    let before=fs::metadata(&input)?.len();let after=fs::metadata(&output)?.len();
    println!("Samples per channel: {}; FLAC: {} -> {} bytes ({:.2}% saved)",count/h.channels as u64,before,after,100.0*(1.0-after as f64/before as f64));Ok(())
}
fn main(){if let Err(e)=run(){eprintln!("Error: {e}");std::process::exit(1)}}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn levels(){for x in i16::MIN..=i16::MAX{assert_eq!(quantize(x,1.0,6)%1024,0);}}
    #[test]fn endpoints(){assert_eq!(quantize(-32768,1.0,6),-32768);assert_eq!(quantize(32767,1.0,6),31744);}
    #[test]fn rounding(){assert_eq!(quantize(700,1.0,6),1024);assert_eq!(quantize(-700,1.0,6),-1024);}
}
