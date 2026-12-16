//! 分卷、压缩与哈希
//!
//! 压缩发生在分卷之前：`wire_size` 是压缩后大小，`wire_hash` 是压缩后哈希，
//! `file_hash` 始终是原始文件哈希（续传与最终校验）。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{OptransError, OptransResult};
use crate::protocol::{DEFAULT_VOLUME_SIZE, MAX_BLOCKS_PER_VOLUME};

/// 单个分卷
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeInfo {
    pub id: u8,
    /// 在 wire 文件中的起始偏移
    pub offset: u64,
    pub len: u64,
}

/// 计算文件 blake3 哈希
pub fn hash_file(path: &Path) -> OptransResult<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// 传输用 wire 文件（原始文件或压缩临时文件）
pub struct WireFile {
    pub path: PathBuf,
    pub size: u64,
    pub zstd_used: bool,
    /// 是否需要在结束时删除（压缩临时文件）
    pub temp: bool,
}

impl WireFile {
    pub fn cleanup(&self) {
        if self.temp {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for WireFile {
    fn drop(&mut self) {
        // 出错提前返回时也清理临时文件；正常结束时重复删除无害
        if self.temp {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 用 zstd 压缩到临时文件；压缩收益不足时回退原文件
pub fn prepare_wire_file(src: &Path) -> OptransResult<WireFile> {
    let file_size = std::fs::metadata(src)
        .map_err(|e| OptransError::Io(e))?
        .len();
    if file_size == 0 {
        return Err(OptransError::InvalidArgument("源文件为空".to_string()));
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("optrans-{}-{}.zst", std::process::id(), stamp));

    let result = (|| -> OptransResult<u64> {
        let mut input = File::open(src)?;
        let out = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        let mut enc = zstd::stream::write::Encoder::new(out, 3).map_err(|e| OptransError::Io(e))?;
        std::io::copy(&mut input, &mut enc)?;
        let out = enc.finish().map_err(|e| OptransError::Io(e))?;
        out.sync_all()?;
        Ok(std::fs::metadata(&tmp)?.len())
    })();

    match result {
        Ok(compressed) if compressed < file_size => Ok(WireFile {
            path: tmp,
            size: compressed,
            zstd_used: true,
            temp: true,
        }),
        _ => {
            let _ = std::fs::remove_file(&tmp);
            Ok(WireFile {
                path: src.to_path_buf(),
                size: file_size,
                zstd_used: false,
                temp: false,
            })
        }
    }
}

/// 分卷：返回每卷偏移与长度；超过 255 卷时报错（RaptorQ 的 Z 上限）
pub fn plan_volumes(wire_size: u64, volume_size: u64) -> OptransResult<Vec<VolumeInfo>> {
    let volume_size = volume_size.max(64 * 1024);
    let volume_size = volume_size.min(u32::MAX as u64);
    let count = wire_size.div_ceil(volume_size);
    if count == 0 || count > 255 {
        return Err(OptransError::InvalidArgument(format!(
            "分卷数量非法: {}（wire {} 字节，卷大小 {}）",
            count, wire_size, volume_size
        )));
    }
    let mut vols = Vec::with_capacity(count as usize);
    let mut offset = 0u64;
    for id in 0..count {
        let len = volume_size.min(wire_size - offset);
        vols.push(VolumeInfo {
            id: id as u8,
            offset,
            len,
        });
        offset += len;
    }
    Ok(vols)
}

/// 默认卷大小下的分卷（供 CLI 默认值使用）
pub fn default_volumes(wire_size: u64) -> OptransResult<Vec<VolumeInfo>> {
    plan_volumes(wire_size, DEFAULT_VOLUME_SIZE)
}

/// 从文件读一段（发送端按源块读取）
pub fn read_range(file: &mut File, offset: u64, len: usize) -> OptransResult<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// 把一段写回文件指定偏移（接收端按源块落盘）
pub fn write_range(file: &mut File, offset: u64, data: &[u8]) -> OptransResult<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)?;
    Ok(())
}

/// 校验分卷规划不会超过每卷源块上限
pub fn check_block_limit(vol: &VolumeInfo, symbol_size: u16) -> OptransResult<()> {
    let oti = crate::common::raptor::make_oti(vol.len, symbol_size);
    if u32::from(oti.source_blocks()) > MAX_BLOCKS_PER_VOLUME {
        return Err(OptransError::InvalidArgument(format!(
            "分卷 {} 的源块数 {} 超过上限 {}（请增大 --volume-size 或符号大小）",
            vol.id,
            oti.source_blocks(),
            MAX_BLOCKS_PER_VOLUME
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_cover_wire_exactly() {
        let vols = plan_volumes(10 * 1024 * 1024 + 123, 4 * 1024 * 1024).unwrap();
        assert_eq!(vols.len(), 3);
        assert_eq!(vols[0].offset, 0);
        assert_eq!(vols[0].len, 4 * 1024 * 1024);
        assert_eq!(vols[2].offset, 8 * 1024 * 1024);
        assert_eq!(vols[2].len, 2 * 1024 * 1024 + 123);
    }

    #[test]
    fn rejects_too_many_volumes() {
        assert!(plan_volumes(1 << 40, 1 << 20).is_err());
    }

    #[test]
    fn hash_is_stable() {
        let path = std::env::temp_dir().join(format!("optrans-hash-{}.bin", std::process::id()));
        std::fs::write(&path, b"hello optrans").unwrap();
        let h1 = hash_file(&path).unwrap();
        let h2 = hash_file(&path).unwrap();
        assert_eq!(h1, h2);
        let _ = std::fs::remove_file(&path);
    }
}
