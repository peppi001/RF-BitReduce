//! Optional bounded compressed-input snapshot and seekable libFLAC RAM source.
use super::*;

#[derive(Clone,Copy)]
pub(super) enum Source<'a> {
    File(&'a Path),
    Ram(&'a [u8]),
}

#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) enum Mode { Auto, Off, Ram }
impl Mode {
    pub(super) fn parse(s:&str)->Result<Self>{
        match s{
            "auto"=>Ok(Self::Auto),"off"=>Ok(Self::Off),"ram"=>Ok(Self::Ram),
            _=>Err(fail("Cache must be auto, off or ram")),
        }
    }
}

#[cfg(windows)]
fn available_memory()->Option<u64>{
    #[repr(C)]
    struct MemoryStatus {
        length:u32, load:u32, total_phys:u64, avail_phys:u64,
        total_page:u64, avail_page:u64, total_virtual:u64,
        avail_virtual:u64, avail_extended:u64,
    }
    #[link(name="kernel32")]
    extern "system" { fn GlobalMemoryStatusEx(status:*mut MemoryStatus)->i32; }
    let mut status:MemoryStatus=unsafe{std::mem::zeroed()};
    status.length=std::mem::size_of::<MemoryStatus>() as u32;
    if unsafe{GlobalMemoryStatusEx(&mut status)}==0{return None}
    Some(status.avail_phys.min(status.avail_page).min(status.avail_virtual))
}

#[cfg(target_os="linux")]
fn available_memory()->Option<u64>{
    let info=fs::read_to_string("/proc/meminfo").ok()?;
    let available=info.lines().find(|line|line.starts_with("MemAvailable:"))?
        .split_whitespace().nth(1)?.parse::<u64>().ok()?.saturating_mul(1024);
    // Honor cgroup v2 memory limits when the current process is constrained.
    let mut result=available;
    if let Ok(groups)=fs::read_to_string("/proc/self/cgroup"){
        if let Some(group)=groups.lines().find_map(|l|l.strip_prefix("0::")){
            let root=Path::new("/sys/fs/cgroup");
            let mut dir=root.join(group.trim_start_matches('/'));
            loop{
                if let (Ok(max),Ok(used))=(fs::read_to_string(dir.join("memory.max")),fs::read_to_string(dir.join("memory.current"))){
                    if let (Ok(max),Ok(used))=(max.trim().parse::<u64>(),used.trim().parse::<u64>()){
                        result=result.min(max.saturating_sub(used));
                    }
                }
                if dir==root || !dir.pop() || !dir.starts_with(root){break}
            }
        }
    }
    Some(result)
}
#[cfg(not(any(windows,target_os="linux")))]
fn available_memory()->Option<u64>{None}

#[cfg(windows)]
fn remote_path(path:&Path)->bool{
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component,Prefix};
    #[link(name="kernel32")]
    extern "system" {fn GetDriveTypeW(root:*const u16)->u32;}
    let absolute=match std::path::absolute(path){Ok(p)=>p,Err(_)=>return false};
    if let Some(Component::Prefix(prefix))=absolute.components().next(){
        match prefix.kind(){
            Prefix::UNC(..)|Prefix::VerbatimUNC(..)=>return true,
            Prefix::Disk(letter)|Prefix::VerbatimDisk(letter)=>{
                let root=std::ffi::OsString::from(format!("{}:\\",letter as char));
                let wide:Vec<u16>=root.encode_wide().chain(std::iter::once(0)).collect();
                return unsafe{GetDriveTypeW(wide.as_ptr())}==4; // DRIVE_REMOTE
            }
            _=>{}
        }
    }
    false
}
#[cfg(not(windows))]
fn remote_path(_: &Path)->bool{false}

const GIB:u64=1024*1024*1024;
fn budget(available:u64)->u64{
    // At least 2 GiB and half of currently available memory remain outside
    // this cache, including codec workers, OS, and other processes.
    (available/2).min(available.saturating_sub(2*GIB)).min(8*GIB)
}
fn load_bytes(path:&Path,size:u64)->Result<Vec<u8>>{
    let size=usize::try_from(size)?;
    let mut data=Vec::new();
    data.try_reserve_exact(size).map_err(|_|fail("Could not allocate compressed input cache"))?;
    let mut file=File::open(path)?;
    let mut scratch=vec![0u8;8*1024*1024];
    let mut progress=Progress::new("Caching compressed input", "B", Some(size as u64));
    while data.len()<size {
        let n=(size-data.len()).min(scratch.len());
        let read=file.read(&mut scratch[..n])?;
        if read==0{return Err(fail("Input shortened during RAM caching"))}
        data.extend_from_slice(&scratch[..read]);
        progress.advance(read as u64);
    }
    let mut extra=[0u8;1];
    if file.read(&mut extra)?!=0{return Err(fail("Input grew during RAM caching"))}
    progress.finish();
    Ok(data)
}

pub(super) fn load(path:&Path,mode:Mode)->Result<Option<Vec<u8>>>{
    if mode==Mode::Off || (mode==Mode::Auto&&!remote_path(path)){
        eprintln!("Input cache: file (OS cache)");
        return Ok(None)
    }
    let size=fs::metadata(path)?.len();
    let limit=available_memory().map(budget).unwrap_or(0);
    if size==0 || size>limit || size>usize::MAX as u64 {
        if mode==Mode::Ram{return Err(fail("Input exceeds safe RAM cache budget; use --cache off"))}
        eprintln!("Input cache: file ({} MiB input, {} MiB RAM budget)",size/1048576,limit/1048576);
        return Ok(None)
    }
    // Reserve/read only after checking the memory budget. If RAM allocation
    // fails in automatic mode, keep the regular streaming path.
    match load_bytes(path,size){
        Ok(bytes)=>{
            eprintln!("Input cache: RAM ({:.1} MiB compressed; shared by all decoders)",bytes.len() as f64/1048576.0);
            Ok(Some(bytes))
        }
        Err(e) if mode==Mode::Auto && e.to_string()=="Could not allocate compressed input cache"=>{
            eprintln!("Input cache: file (RAM allocation failed)");
            Ok(None)
        }
        Err(e)=>Err(e)
    }
}

// One cursor per libFLAC decoder; all cursors borrow the same immutable
// compressed input. The callback context remains owned by the caller.
pub(super) struct Cursor<'a>{
    bytes:&'a [u8],
    pos:usize,
    user:*mut c_void,
    write:flac::FLAC__StreamDecoderWriteCallback,
    error:flac::FLAC__StreamDecoderErrorCallback,
}
impl<'a> Cursor<'a>{
    pub(super) fn new()->Self{
        Self{bytes:&[],pos:0,user:std::ptr::null_mut(),write:None,error:None}
    }
    pub(super) unsafe fn init(
        &mut self,source:Source<'a>,decoder:*mut flac::FLAC__StreamDecoder,
        write:flac::FLAC__StreamDecoderWriteCallback,error:flac::FLAC__StreamDecoderErrorCallback,
        user:*mut c_void,
    )->Result<flac::FLAC__StreamDecoderInitStatus>{
        match source{
            Source::File(path)=>{
                let name=path_cstr(path)?;
                Ok(flac::FLAC__stream_decoder_init_file(decoder,name.as_ptr(),write,None,error,user))
            }
            Source::Ram(bytes)=>{
                self.bytes=bytes;self.pos=0;self.user=user;self.write=write;self.error=error;
                Ok(flac::FLAC__stream_decoder_init_stream(
                    decoder,Some(read),Some(seek),Some(tell),Some(length),Some(eof),
                    Some(forward_write),None,Some(forward_error),(self as *mut Self).cast()))
            }
        }
    }
}
unsafe extern "C" fn read(_: *const flac::FLAC__StreamDecoder,dst:*mut u8,n:*mut usize,user:*mut c_void)->flac::FLAC__StreamDecoderReadStatus{
    let c=&mut *user.cast::<Cursor<'_>>();
    if *n==0{return flac::FLAC__STREAM_DECODER_READ_STATUS_ABORT}
    let count=(*n).min(c.bytes.len()-c.pos);
    *n=count;
    if count==0{return flac::FLAC__STREAM_DECODER_READ_STATUS_END_OF_STREAM}
    std::ptr::copy_nonoverlapping(c.bytes.as_ptr().add(c.pos),dst,count);
    c.pos+=count;
    flac::FLAC__STREAM_DECODER_READ_STATUS_CONTINUE
}
unsafe extern "C" fn seek(_: *const flac::FLAC__StreamDecoder,pos:u64,user:*mut c_void)->flac::FLAC__StreamDecoderSeekStatus{
    let c=&mut *user.cast::<Cursor<'_>>();
    if pos>c.bytes.len() as u64{return flac::FLAC__STREAM_DECODER_SEEK_STATUS_ERROR}
    c.pos=pos as usize;
    flac::FLAC__STREAM_DECODER_SEEK_STATUS_OK
}
unsafe extern "C" fn tell(_: *const flac::FLAC__StreamDecoder,pos:*mut u64,user:*mut c_void)->flac::FLAC__StreamDecoderTellStatus{
    *pos=(*user.cast::<Cursor<'_>>()).pos as u64;
    flac::FLAC__STREAM_DECODER_TELL_STATUS_OK
}
unsafe extern "C" fn length(_: *const flac::FLAC__StreamDecoder,len:*mut u64,user:*mut c_void)->flac::FLAC__StreamDecoderLengthStatus{
    let c=&*user.cast::<Cursor<'_>>();
    *len=c.bytes.len() as u64;
    flac::FLAC__STREAM_DECODER_LENGTH_STATUS_OK
}
unsafe extern "C" fn eof(_: *const flac::FLAC__StreamDecoder,user:*mut c_void)->flac::FLAC__bool{
    let c=&*user.cast::<Cursor<'_>>();
    (c.pos==c.bytes.len()) as flac::FLAC__bool
}
unsafe extern "C" fn forward_write(decoder:*const flac::FLAC__StreamDecoder,frame:*const flac::FLAC__Frame,planes:*const *const i32,user:*mut c_void)->flac::FLAC__StreamDecoderWriteStatus{
    let c=&*user.cast::<Cursor<'_>>();
    match c.write{Some(f)=>f(decoder,frame,planes,c.user),None=>flac::FLAC__STREAM_DECODER_WRITE_STATUS_ABORT}
}
unsafe extern "C" fn forward_error(decoder:*const flac::FLAC__StreamDecoder,status:flac::FLAC__StreamDecoderErrorStatus,user:*mut c_void){
    let c=&*user.cast::<Cursor<'_>>();
    if let Some(f)=c.error{f(decoder,status,c.user)}
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn safe_cache_budget(){
        assert_eq!(budget(GIB),0);
        assert_eq!(budget(4*GIB),2*GIB);
        assert_eq!(budget(64*GIB),8*GIB);
    }
}
