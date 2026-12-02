//! Read backwards across a Run's rotated files, seeking only as far as
//! needed for the requested number of lines.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

pub(crate) fn read(files: &[PathBuf], count: usize) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    for path in files.iter().rev() {
        if lines.len() == count {
            break;
        }
        let mut file = File::open(path)?;
        let end = file.seek(SeekFrom::End(0))?;
        let mut pos = end;
        let mut remaining = count - lines.len();
        let mut block = [0; 8192];
        'scan: while pos > 0 {
            let size = pos.min(block.len() as u64) as usize;
            pos -= size as u64;
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut block[..size])?;
            for i in (0..size).rev() {
                let next = pos + i as u64 + 1;
                if block[i] == b'\n' && next < end {
                    remaining -= 1;
                    if remaining == 0 {
                        pos = next;
                        break 'scan;
                    }
                }
            }
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut tail = String::new();
        file.take(end - pos).read_to_string(&mut tail)?;
        lines.extend(tail.lines().rev().map(String::from));
    }
    lines.reverse();
    Ok(lines)
}
