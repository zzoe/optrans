//! 块级 FEC（前向纠错）编解码
//!
//! 将数据块作为 RS 纠删码的分片：每组 k 个数据分片 + m 个校验分片，
//! 接收端收到任意 k 个分片即可恢复该组全部数据分片。
//!
//! 与 `encoder/reed_solomon.rs` 的帧内字节级 RS(255,217) 互补：
//! - 帧内 RS：纠正单帧内的字节错误（捕获噪声）
//! - 块级 FEC：纠正整块丢失（Horizon 协议层漏帧）
//!
//! ## 实现
//!
//! 复用 `reed-solomon` crate（无 build script，无依赖链兼容性问题）。
//! 块级 FEC 的符号是"分片的同一字节位置"：对每个字节位置 i 独立做
//! 一次 RS(k+m, k) 编码/解码。Encoder/Decoder 实例复用，避免重建生成多项式。
//!
//! RS(255,k) 上限 k+m ≤ 255，本项目 k=128 m=64 → 192 < 256（decoder.assert）。

use crate::common::constants::{FEC_DATA_SHARDS, FEC_PARITY_SHARDS};
use crate::common::error::{OptransError, OptransResult};
use reed_solomon::{Decoder, Encoder};

/// FEC 编码器：对一组等长数据分片生成校验分片
pub struct FecEncoder {
    /// 复用 reed-solomon 编码器（ecc_len = m）
    encoder: Encoder,
    /// 数据分片数 k（实际生效的参数，而非全局常量）
    k: usize,
    /// 校验分片数 m
    m: usize,
}

impl FecEncoder {
    /// 创建默认参数（k=128, m=64）的 FEC 编码器
    pub fn new() -> OptransResult<Self> {
        Self::with_params(FEC_DATA_SHARDS, FEC_PARITY_SHARDS)
    }

    /// 创建指定参数的 FEC 编码器
    ///
    /// `data_shards`(k) 与 `parity_shards`(m) 均会真正生效（保存为实例字段）。
    pub fn with_params(data_shards: usize, parity_shards: usize) -> OptransResult<Self> {
        validate_fec_params(data_shards, parity_shards)?;
        Ok(FecEncoder {
            encoder: Encoder::new(parity_shards),
            k: data_shards,
            m: parity_shards,
        })
    }

    /// 对一组数据分片生成校验分片
    ///
    /// # 参数
    /// - `data_shards`: k 个等长数据分片（每个长度 = shard_size）
    ///
    /// # 返回
    /// - m 个校验分片（每个长度 = shard_size）
    ///
    /// # 算法
    /// 逐字节位置 i 做 RS(k+m, k) 编码：取 k 个数据分片在第 i 列的字节
    /// 作为消息，encode 生成 m 个校验字节，写入 m 个校验分片的第 i 列。
    pub fn encode(&self, data_shards: &[Vec<u8>]) -> OptransResult<Vec<Vec<u8>>> {
        let k = self.k;
        let m = self.m;

        if data_shards.len() != k {
            return Err(OptransError::InvalidArgument(format!(
                "数据分片数不匹配: 期望 {}，实际 {}",
                k,
                data_shards.len()
            )));
        }

        let shard_size = data_shards[0].len();
        for (i, s) in data_shards.iter().enumerate() {
            if s.len() != shard_size {
                return Err(OptransError::InvalidArgument(format!(
                    "数据分片长度不一致: 分片[0]={}, 分片[{}]={}",
                    shard_size,
                    i,
                    s.len()
                )));
            }
        }

        // 预分配 m 个校验分片
        let mut parity: Vec<Vec<u8>> = vec![vec![0u8; shard_size]; m];
        // 列缓冲：k 个数据字节
        let mut col = vec![0u8; k];

        for i in 0..shard_size {
            // 收集第 i 列的 k 个数据字节
            for (j, shard) in data_shards.iter().enumerate().take(k) {
                col[j] = shard[i];
            }
            // RS 编码：返回 [data(k) | ecc(m)]
            let encoded = self.encoder.encode(&col);
            // 提取后 m 字节作为该列的校验
            for (p, parity_shard) in parity.iter_mut().enumerate().take(m) {
                parity_shard[i] = encoded[k + p];
            }
        }

        Ok(parity)
    }
}

impl Default for FecEncoder {
    fn default() -> Self {
        // 常量参数必过校验（128 + 64 = 192 ≤ 255），无需 expect
        Self {
            encoder: Encoder::new(FEC_PARITY_SHARDS),
            k: FEC_DATA_SHARDS,
            m: FEC_PARITY_SHARDS,
        }
    }
}

/// FEC 解码器：从已收到的分片（数据+校验混合）恢复缺失分片
pub struct FecDecoder {
    /// 复用 reed-solomon 解码器（ecc_len = m）
    decoder: Decoder,
    /// 数据分片数 k（实际生效的参数，而非全局常量）
    k: usize,
    /// 校验分片数 m
    m: usize,
}

impl FecDecoder {
    /// 创建默认参数（k=128, m=64）的 FEC 解码器
    pub fn new() -> OptransResult<Self> {
        Self::with_params(FEC_DATA_SHARDS, FEC_PARITY_SHARDS)
    }

    /// 创建指定参数的 FEC 解码器
    ///
    /// `data_shards`(k) 与 `parity_shards`(m) 均会真正生效（保存为实例字段）。
    pub fn with_params(data_shards: usize, parity_shards: usize) -> OptransResult<Self> {
        validate_fec_params(data_shards, parity_shards)?;
        Ok(FecDecoder {
            decoder: Decoder::new(parity_shards),
            k: data_shards,
            m: parity_shards,
        })
    }

    /// 从已收到的分片恢复全部数据分片
    ///
    /// # 参数
    /// - `shards`: 长度 = k+m 的 Option 数组，Some 表示已收到，None 表示缺失
    ///
    /// # 返回
    /// - 恢复后的 k 个数据分片
    ///
    /// # 算法
    /// 逐字节位置 i 做 RS(k+m, k) 解码：构造 k+m 字节的 msg（缺失位置填 0），
    /// 将缺失位置索引作为 erasures 传给 decoder.correct，恢复后取前 k 字节。
    pub fn reconstruct_data(
        &self,
        shards: &mut [Option<Vec<u8>>],
    ) -> OptransResult<Vec<Vec<u8>>> {
        let k = self.k;
        let m = self.m;

        if shards.len() != k + m {
            return Err(OptransError::InvalidArgument(format!(
                "分片总数不匹配: 期望 {}，实际 {}",
                k + m,
                shards.len()
            )));
        }

        let present = shards.iter().filter(|s| s.is_some()).count();
        if present < k {
            return Err(OptransError::RsDecode(format!(
                "FEC 恢复失败: 已收到 {} 分片，至少需要 {} 分片",
                present, k
            )));
        }

        // 分片长度取最长者，不能假设等长：帧级长度头（载荷前 4 字节
        // total_len）不在 RS 保护范围内，单个模块误码即可让整帧截短，
        // 而内部 RS 块仍能全部通过。实测 359MB 传输中出现 50549 → 50487
        // 的短分片，旧实现按首个分片长度逐列索引直接 panic。
        let shard_size = shards
            .iter()
            .filter_map(|s| s.as_ref().map(|v| v.len()))
            .max()
            .ok_or_else(|| OptransError::RsDecode("无可用分片确定 shard_size".to_string()))?;

        // 截短分片（长度 < shard_size）按长度升序排列，逐列解码时依次并入 erasures
        let mut shorts: Vec<(usize, usize)> = shards
            .iter()
            .enumerate()
            .filter_map(|(j, s)| {
                s.as_ref()
                    .filter(|v| v.len() < shard_size)
                    .map(|v| (v.len(), j))
            })
            .collect();
        shorts.sort_unstable();

        // 恢复后的 k 个数据分片
        let mut recovered: Vec<Vec<u8>> = vec![vec![0u8; shard_size]; k];

        // 全部分片完整（等长且无缺失）：直接复制数据分片
        if shorts.is_empty() && shards.iter().take(k + m).all(|s| s.is_some()) {
            for (i, shard) in shards.iter().enumerate().take(k) {
                if let Some(s) = shard {
                    recovered[i] = s.clone();
                }
            }
            return Ok(recovered);
        }

        // 逐列解码，列之间完全独立：按列切块并行（实测逐列串行两组约 8s）
        let shard_refs: Vec<Option<&[u8]>> = shards.iter().map(|s| s.as_deref()).collect();
        let workers = column_worker_count(shard_size);
        if workers <= 1 {
            recovered = decode_shard_columns(
                self.decoder,
                &shard_refs,
                &shorts,
                k,
                m,
                0,
                shard_size,
            )?;
        } else {
            let chunk = shard_size.div_ceil(workers);
            let ranges: Vec<(usize, usize)> = (0..workers)
                .map(|t| (t * chunk, ((t + 1) * chunk).min(shard_size)))
                .filter(|(lo, hi)| lo < hi)
                .collect();
            let parts: Vec<OptransResult<Vec<Vec<u8>>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = ranges
                    .iter()
                    .map(|&(lo, hi)| {
                        let shard_refs = &shard_refs;
                        let shorts = &shorts;
                        let decoder = self.decoder;
                        scope.spawn(move || {
                            decode_shard_columns(decoder, shard_refs, shorts, k, m, lo, hi)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("FEC 解码线程 panic"))
                    .collect()
            });
            for (t, part) in parts.into_iter().enumerate() {
                let part = part?;
                let lo = ranges[t].0;
                for (j, col) in part.into_iter().enumerate().take(k) {
                    recovered[j][lo..lo + col.len()].copy_from_slice(&col);
                }
            }
        }

        // 将恢复的分片写回 shards（便于区分已恢复与原有）
        let erasure_positions: Vec<usize> = shards
            .iter()
            .enumerate()
            .filter_map(|(j, s)| match s {
                None => Some(j),
                Some(v) if v.len() < shard_size => Some(j),
                _ => None,
            })
            .collect();
        for pos in erasure_positions {
            if pos < k {
                shards[pos] = Some(recovered[pos].clone());
            }
        }

        Ok(recovered)
    }
}

/// 并行解码的线程数：小分片（测试/短帧）保持单线程，避免线程开销
fn column_worker_count(shard_size: usize) -> usize {
    if shard_size < 8192 {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
}

/// 解码 `[lo, hi)` 列，返回 k 个数据分片在该列区间上的字节。
///
/// 可用性判定与串行版一致：None 或「当前列已超过其长度」的分片视为 erasure。
fn decode_shard_columns(
    decoder: Decoder,
    shards: &[Option<&[u8]>],
    shorts: &[(usize, usize)],
    k: usize,
    m: usize,
    lo: usize,
    hi: usize,
) -> OptransResult<Vec<Vec<u8>>> {
    // 起跑点之前就已截短的分片，整段区间内都不可用
    let mut next_short = shorts.partition_point(|&(len, _)| len <= lo);
    let mut erasures: Vec<u8> = shards
        .iter()
        .enumerate()
        .filter_map(|(j, s)| match s {
            None => Some(j as u8),
            Some(v) if v.len() <= lo => Some(j as u8),
            _ => None,
        })
        .collect();

    let mut out: Vec<Vec<u8>> = vec![vec![0u8; hi - lo]; k];
    let mut msg = vec![0u8; k + m];
    for i in lo..hi {
        // 列号越过短分片长度后，把它并入 erasures
        while next_short < shorts.len() && shorts[next_short].0 <= i {
            let idx = shorts[next_short].1 as u8;
            if !erasures.contains(&idx) {
                erasures.push(idx);
            }
            next_short += 1;
        }
        if k + m - erasures.len() < k {
            return Err(OptransError::RsDecode(format!(
                "FEC 重构失败: 第 {} 字节可用分片 {} 个，少于 {}（存在截短的分片）",
                i,
                k + m - erasures.len(),
                k
            )));
        }
        // 构造 msg：可用分片取字节，缺失位置填 0
        for (j, shard) in shards.iter().enumerate() {
            msg[j] = match shard {
                Some(s) if s.len() > i => s[i],
                _ => 0,
            };
        }
        // 解码（带已知 erasures）
        let corrected = decoder
            .correct(&msg, Some(&erasures))
            .map_err(|e| OptransError::RsDecode(format!("FEC 重构失败: {:?}", e)))?;
        // 取前 k 字节作为数据
        for (j, rec) in out.iter_mut().enumerate() {
            rec[i - lo] = corrected[j];
        }
    }
    Ok(out)
}

impl Default for FecDecoder {
    fn default() -> Self {
        // 常量参数必过校验（128 + 64 = 192 ≤ 255），无需 expect
        Self {
            decoder: Decoder::new(FEC_PARITY_SHARDS),
            k: FEC_DATA_SHARDS,
            m: FEC_PARITY_SHARDS,
        }
    }
}

/// 校验 FEC 参数合法性：k、m 至少为 1，且 k+m ≤ 255（GF(2^8) 上限）
fn validate_fec_params(data_shards: usize, parity_shards: usize) -> OptransResult<()> {
    if data_shards == 0 || parity_shards == 0 {
        return Err(OptransError::InvalidArgument(format!(
            "FEC 参数必须均为正数: k={} m={}",
            data_shards, parity_shards
        )));
    }
    if data_shards + parity_shards > 255 {
        return Err(OptransError::InvalidArgument(format!(
            "FEC 参数超出 GF(2^8) 上限: k={} + m={} = {} > 255",
            data_shards,
            parity_shards,
            data_shards + parity_shards
        )));
    }
    Ok(())
}

/// 计算给定数据块数需要的 FEC 组数
///
/// 每组最多 k 个数据分片，不足 k 的最后一组也算一组
pub fn fec_group_count(total_blocks: usize) -> u32 {
    let k = FEC_DATA_SHARDS;
    ((total_blocks + k - 1) / k) as u32
}

/// 计算数据块所属的 FEC 组号和组内索引
pub fn block_to_group(block_index: u32) -> (u16, u16) {
    let k = FEC_DATA_SHARDS as u32;
    ((block_index / k) as u16, (block_index % k) as u16)
}

/// 计算 FEC 组号和组内索引对应的数据块索引
pub fn group_to_block(group_idx: u16, in_group_idx: u16) -> u32 {
    (group_idx as u32) * (FEC_DATA_SHARDS as u32) + (in_group_idx as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fec_encode_decode_no_loss() {
        // 无丢失：直接读取数据分片
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 256;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| vec![(i % 256) as u8; shard_size])
            .collect();

        let parity = encoder.encode(&data).unwrap();
        assert_eq!(parity.len(), FEC_PARITY_SHARDS);

        // 无丢失，所有分片都在
        let mut shards: Vec<Option<Vec<u8>>> = data.into_iter().map(Some).collect();
        shards.extend(parity.into_iter().map(Some));

        let decoder = FecDecoder::new().unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        assert_eq!(recovered.len(), k);
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &vec![(i % 256) as u8; shard_size]);
        }
    }

    #[test]
    fn test_fec_recover_data_loss() {
        // 丢失部分数据分片，用校验分片恢复
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 128;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| vec![((i * 7) % 256) as u8; shard_size])
            .collect();

        let parity = encoder.encode(&data).unwrap();

        // 构造全部分片
        let mut shards: Vec<Option<Vec<u8>>> = data.into_iter().map(Some).collect();
        shards.extend(parity.into_iter().map(Some));

        // 丢失 30 个数据分片（< m=64，可恢复）
        for i in [0, 1, 5, 10, 50, 100, 127] {
            shards[i] = None;
        }

        let decoder = FecDecoder::new().unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &vec![((i * 7) % 256) as u8; shard_size], "分片 {} 恢复错误", i);
        }
    }

    #[test]
    fn test_fec_recover_parity_loss() {
        // 丢失部分校验分片和数据分片的混合，仍可恢复
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 64;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| vec![i as u8; shard_size])
            .collect();

        let parity = encoder.encode(&data).unwrap();

        let mut shards: Vec<Option<Vec<u8>>> = data.into_iter().map(Some).collect();
        shards.extend(parity.into_iter().map(Some));

        // 丢失 10 个数据 + 20 个校验 = 30 个，< k=128 可恢复
        for i in 0..10 {
            shards[i] = None;
        }
        for i in k..k + 20 {
            shards[i] = None;
        }

        let decoder = FecDecoder::new().unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &vec![i as u8; shard_size]);
        }
    }

    #[test]
    fn test_fec_short_shard_does_not_panic() {
        // 回归：帧级长度头误码会让整帧截短（内部 RS 块仍全部通过），
        // 旧实现按首个分片长度逐列索引直接 panic（index == len）。
        // 短分片超出其长度的列必须按 erasure 处理。
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 256;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| vec![((i * 13) % 251) as u8; shard_size])
            .collect();

        let parity = encoder.encode(&data).unwrap();

        let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        // 丢失 2 个数据块
        shards[5] = None;
        shards[90] = None;
        // 一个校验分片被截短 7 字节
        for (p, mut shard) in parity.into_iter().enumerate() {
            if p == 0 {
                shard.truncate(shard_size - 7);
            }
            shards.push(Some(shard));
        }

        let decoder = FecDecoder::new().unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &data[i], "分片 {} 恢复错误", i);
        }
    }

    #[test]
    fn test_fec_parallel_columns_recover() {
        // 大分片走按列并行解码路径（shard_size ≥ 8192）：结果须与串行一致
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 8192;
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| (0..shard_size).map(|j| ((i * 31 + j * 7) % 256) as u8).collect())
            .collect();

        let parity = encoder.encode(&data).unwrap();

        let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        shards[3] = None;
        shards[77] = None;
        for (p, mut shard) in parity.into_iter().enumerate() {
            if p == 0 {
                shard.truncate(shard_size - 5);
            }
            shards.push(Some(shard));
        }

        let decoder = FecDecoder::new().unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &data[i], "分片 {} 并行恢复错误", i);
        }
    }

    #[test]
    fn test_fec_too_many_loss() {
        // 丢失超过 m 个，无法恢复
        let encoder = FecEncoder::new().unwrap();
        let k = FEC_DATA_SHARDS;
        let shard_size = 32;
        let data: Vec<Vec<u8>> = (0..k).map(|_| vec![0u8; shard_size]).collect();
        let parity = encoder.encode(&data).unwrap();

        let mut shards: Vec<Option<Vec<u8>>> = data.into_iter().map(Some).collect();
        shards.extend(parity.into_iter().map(Some));

        // 丢失 m+1 = 65 个数据分片
        for i in 0..(FEC_PARITY_SHARDS + 1) {
            shards[i] = None;
        }

        let decoder = FecDecoder::new().unwrap();
        assert!(decoder.reconstruct_data(&mut shards).is_err());
    }

    #[test]
    fn test_fec_custom_params_roundtrip() {
        // 自定义参数 k=8 m=4 必须真正生效：丢 4 个分片可恢复，5 个则失败
        let k = 8;
        let m = 4;
        let shard_size = 64;
        let encoder = FecEncoder::with_params(k, m).unwrap();
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| vec![((i * 31) % 256) as u8; shard_size])
            .collect();
        let parity = encoder.encode(&data).unwrap();
        assert_eq!(parity.len(), m);

        // 丢 3 个数据 + 1 个校验 = 4 个（= m，可恢复）
        let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        shards.extend(parity.iter().cloned().map(Some));
        shards[0] = None;
        shards[3] = None;
        shards[7] = None;
        shards[k + 1] = None;

        let decoder = FecDecoder::with_params(k, m).unwrap();
        let recovered = decoder.reconstruct_data(&mut shards).unwrap();
        for (i, s) in recovered.iter().enumerate() {
            assert_eq!(s, &data[i], "分片 {} 恢复错误", i);
        }

        // 丢 5 个（> m）应失败
        let mut shards2: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        shards2.extend(parity.iter().cloned().map(Some));
        for i in 0..5 {
            shards2[i] = None;
        }
        assert!(decoder.reconstruct_data(&mut shards2).is_err());
    }

    #[test]
    fn test_fec_params_reject_invalid() {
        assert!(FecEncoder::with_params(0, 4).is_err());
        assert!(FecEncoder::with_params(4, 0).is_err());
        assert!(FecEncoder::with_params(200, 100).is_err());
        assert!(FecDecoder::with_params(0, 4).is_err());
        assert!(FecDecoder::with_params(200, 100).is_err());
    }

    #[test]
    fn test_fec_group_helpers() {
        // group 计算辅助函数
        assert_eq!(fec_group_count(0), 0);
        assert_eq!(fec_group_count(1), 1);
        assert_eq!(fec_group_count(128), 1);
        assert_eq!(fec_group_count(129), 2);
        assert_eq!(fec_group_count(256), 2);

        assert_eq!(block_to_group(0), (0, 0));
        assert_eq!(block_to_group(127), (0, 127));
        assert_eq!(block_to_group(128), (1, 0));
        assert_eq!(block_to_group(256), (2, 0));

        assert_eq!(group_to_block(0, 0), 0);
        assert_eq!(group_to_block(1, 0), 128);
        assert_eq!(group_to_block(2, 10), 266);
    }
}
