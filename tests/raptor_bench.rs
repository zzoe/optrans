//! RaptorQ 吞吐基准（S0 gate）
//!
//! 默认不随 `cargo test` 运行，避免拖慢常规回归：
//! `cargo test --release --test raptor_bench -- --ignored --nocapture`

use std::time::Instant;

use optrans::common::raptor::{
    BlockDecoder, block_len, block_offset, block_symbols, encode_block, make_oti,
};

fn run_case(size: usize, symbol: u16, repair_ratio: f64, loss_ratio: f64) {
    let oti = make_oti(size as u64, symbol);
    let z = oti.source_blocks() as u32;
    let data: Vec<u8> = (0..size)
        .map(|i| (i.wrapping_mul(31) % 251) as u8)
        .collect();

    let t0 = Instant::now();
    let mut packets = Vec::new();
    for b in 0..z {
        let off = block_offset(&oti, b) as usize;
        let len = block_len(&oti, b);
        let end = (off + len).min(size);
        let k = block_symbols(&oti, b);
        let repair = (k as f64 * repair_ratio).ceil() as u32;
        let (sys, rep) = encode_block(&oti, b, &data[off..end], repair);
        packets.extend(sys);
        packets.extend(rep);
    }
    let enc = t0.elapsed();

    let t1 = Instant::now();
    let mut decoders: Vec<BlockDecoder> = (0..z).map(|b| BlockDecoder::new(&oti, b)).collect();
    let mut outputs: Vec<Option<Vec<u8>>> = vec![None; z as usize];
    let step = if loss_ratio > 0.0 {
        (1.0 / loss_ratio).round() as usize
    } else {
        0
    };
    for (i, p) in packets.into_iter().enumerate() {
        if step > 0 && i % step == 0 {
            continue;
        }
        let b = p.payload_id().source_block_number() as usize;
        if outputs[b].is_some() {
            continue;
        }
        if let Some(v) = decoders[b].push(p) {
            outputs[b] = Some(v);
        }
    }
    let dec = t1.elapsed();

    for (b, out) in outputs.iter().enumerate() {
        let v = out.as_ref().expect("源块未完成");
        let off = block_offset(&oti, b as u32) as usize;
        let end = (off + block_len(&oti, b as u32)).min(size);
        assert_eq!(&v[..end - off], &data[off..end], "块 {} 内容不一致", b);
    }

    println!(
        "size={}MB symbol={}B Z={} enc={:?} ({:.1} MB/s) dec={:?} ({:.1} MB/s)",
        size / 1024 / 1024,
        symbol,
        z,
        enc,
        size as f64 / 1e6 / enc.as_secs_f64(),
        dec,
        size as f64 / 1e6 / dec.as_secs_f64()
    );
}

#[test]
#[ignore = "吞吐基准，手动以 release 运行"]
fn bench_matrix() {
    for &size in &[4 * 1024 * 1024usize, 16 * 1024 * 1024] {
        for &symbol in &[16 * 1024u16, 32 * 1024, 60_000] {
            // 修复比例必须大于「丢包率 / (1 − 丢包率)」，否则收包数不足 K
            run_case(size, symbol, 0.2, 0.1);
        }
    }
}
