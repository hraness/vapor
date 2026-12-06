//! Local `256d int8` + `256-bit` binary embeddings and Two-Pass Hybrid Search
//! (`256-bit` Hamming coarse pass -> `256d int8` cosine rescoring + `FTS5` BM25 RRF + kept-decision boost).

use std::collections::HashMap;
use vapor_proto::HybridSearchHit;

/// RRF smoothing constant (`k = 60` per Cormack et al.).
pub const RRF_K: f64 = 60.0;

/// Rank multiplier applied to `kept` architectural decisions from `@vapor/forum`.
pub const KEPT_DECISION_BOOST: f64 = 1.4;

/// Deterministically embeds text into a normalized `256d int8` vector and packed `256-bit` (`32-byte`)
/// sign-quantized binary vector using signed token + character-trigram feature hashing.
///
/// Used as the zero-latency standalone fallback when the hardware `VaporML` (`EmbeddingGemma 2`)
/// helper socket is absent (e.g. headless Linux / CI / unit tests).
#[must_use]
pub fn embed_text_256d(text: &str) -> ([i8; 256], [u8; 32]) {
    let mut accum = [0.0f32; 256];
    let lower = text.to_lowercase();

    // Word unigram + bigram features (higher weight for semantic/identifier recall).
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|w| !w.is_empty())
        .collect();

    for (idx, word) in words.iter().enumerate() {
        accumulate_feature(&mut accum, word.as_bytes(), 0x9E37_79B9_7F4A_7C15, 2.5);
        if let Some(next) = words.get(idx + 1) {
            let mut bigram = Vec::with_capacity(word.len() + 1 + next.len());
            bigram.extend_from_slice(word.as_bytes());
            bigram.push(b' ');
            bigram.extend_from_slice(next.as_bytes());
            accumulate_feature(&mut accum, &bigram, 0xBF58_476D_1CE4_E5B9, 1.5);
        }
    }

    // Character 3-grams for morphological & typo resilience.
    let chars: Vec<char> = lower.chars().take(2048).collect();
    for win in chars.windows(3) {
        let mut buf = [0u8; 12];
        let mut n = 0;
        for ch in win {
            n += ch.encode_utf8(&mut buf[n..]).len();
        }
        accumulate_feature(&mut accum, &buf[..n], 0x94D0_49BB_1331_11EB, 0.6);
    }

    // L2 normalize and quantize to [-127, 127] int8 + 256-bit sign bits.
    let norm = accum.iter().map(|v| v * v).sum::<f32>().sqrt();
    let mut vec_int8 = [0i8; 256];
    let mut vec_bits = [0u8; 32];

    if norm > 1e-6 {
        let max_abs = accum
            .iter()
            .map(|v| (v / norm).abs())
            .fold(1e-6f32, f32::max);
        let scale = 127.0 / max_abs;
        for (i, &val) in accum.iter().enumerate() {
            let q = ((val / norm) * scale).round().clamp(-127.0, 127.0) as i8;
            vec_int8[i] = q;
            if val >= 0.0 {
                vec_bits[i / 8] |= 1u8 << (i % 8);
            }
        }
    }

    (vec_int8, vec_bits)
}

fn accumulate_feature(accum: &mut [f32; 256], bytes: &[u8], seed: u64, weight: f32) {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x1000_0000_01B3);
    }
    // Project each feature into 4 signed coordinates (CountSketch / sparse JL projection).
    for k in 0..4u64 {
        let mix = splitmix64(h.wrapping_add(k.wrapping_mul(0x9E37_79B9_7F4A_7C15)));
        let dim = (mix & 0xFF) as usize;
        let sign = if ((mix >> 8) & 1) == 0 {
            weight
        } else {
            -weight
        };
        accum[dim] += sign;
    }
}

const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Computes exact `256-bit` Hamming distance (`0..=256`) using `4 × u64` XOR + `count_ones()`.
#[must_use]
pub fn hamming_distance_256(a: &[u8; 32], b: &[u8; 32]) -> u32 {
    let mut dist = 0u32;
    for chunk_idx in 0..4 {
        let off = chunk_idx * 8;
        let wa = u64::from_le_bytes(a[off..off + 8].try_into().expect("8 bytes"));
        let wb = u64::from_le_bytes(b[off..off + 8].try_into().expect("8 bytes"));
        dist += (wa ^ wb).count_ones();
    }
    dist
}

/// Computes exact cosine similarity (`-1.0..=1.0`) between two `256d int8` vectors.
#[must_use]
pub fn cosine_similarity_int8(a: &[i8; 256], b: &[i8; 256]) -> f64 {
    let mut dot: i64 = 0;
    let mut norm_a: i64 = 0;
    let mut norm_b: i64 = 0;
    for i in 0..256 {
        let va = i64::from(a[i]);
        let vb = i64::from(b[i]);
        dot += va * vb;
        norm_a += va * va;
        norm_b += vb * vb;
    }
    if norm_a == 0 || norm_b == 0 {
        return 0.0;
    }
    (dot as f64) / ((norm_a as f64).sqrt() * (norm_b as f64).sqrt())
}

/// Indexed vector candidate loaded from `_vapor_vec_index`.
#[derive(Debug, Clone)]
pub struct IndexedDoc {
    pub doc_id: String,
    pub kind: String,
    pub project: String,
    pub title: String,
    pub body: String,
    pub is_kept_decision: bool,
    pub query_space: bool,
    pub vec_int8: [i8; 256],
    pub vec_bits: [u8; 32],
}

/// Executes Two-Pass Vector Search (`256-bit` Hamming coarse pass -> `256d int8` cosine rescore)
/// fused with `FTS5` BM25 rankings via Reciprocal Rank Fusion (RRF) + rank boost for `kept` decisions.
#[must_use]
pub fn fuse_two_pass_and_fts(
    docs: &[IndexedDoc],
    fts_ranked_doc_ids: &[String],
    query_int8: &[i8; 256],
    query_bits: &[u8; 32],
    limit: usize,
) -> Vec<HybridSearchHit> {
    if limit == 0 || (docs.is_empty() && fts_ranked_doc_ids.is_empty()) {
        return Vec::new();
    }

    let coarse_cap = (limit.saturating_mul(8)).max(64);

    // Pass 1: 256-bit Hamming coarse scan.
    let mut coarse: Vec<(usize, u32)> = docs
        .iter()
        .enumerate()
        .filter(|(_, d)| d.query_space)
        .map(|(idx, d)| (idx, hamming_distance_256(query_bits, &d.vec_bits)))
        .collect();
    coarse.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| docs[a.0].doc_id.cmp(&docs[b.0].doc_id))
    });
    coarse.truncate(coarse_cap);

    // Pass 2: 256d int8 exact cosine rescoring over coarse winners.
    let mut rescored: Vec<(usize, f64)> = coarse
        .into_iter()
        .map(|(idx, _)| (idx, cosine_similarity_int8(query_int8, &docs[idx].vec_int8)))
        .filter(|(_, sim)| *sim > 0.01)
        .collect();
    rescored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| docs[a.0].doc_id.cmp(&docs[b.0].doc_id))
    });

    // Map doc_id -> metadata & accumulate RRF scores.
    let mut by_id: HashMap<&str, &IndexedDoc> = HashMap::with_capacity(docs.len());
    for d in docs {
        by_id.insert(d.doc_id.as_str(), d);
    }

    let mut rrf_scores: HashMap<String, f64> = HashMap::new();
    for (rank, (idx, _sim)) in rescored.iter().enumerate() {
        let doc_id = &docs[*idx].doc_id;
        *rrf_scores.entry(doc_id.clone()).or_default() += 1.0 / (RRF_K + (rank + 1) as f64);
    }
    for (rank, doc_id) in fts_ranked_doc_ids.iter().enumerate() {
        *rrf_scores.entry(doc_id.clone()).or_default() += 1.0 / (RRF_K + (rank + 1) as f64);
    }

    let mut hits: Vec<HybridSearchHit> = rrf_scores
        .into_iter()
        .filter_map(|(doc_id, base_score)| {
            let doc = by_id.get(doc_id.as_str())?;
            let boosted = doc.is_kept_decision;
            let rrf_score = if boosted {
                base_score * KEPT_DECISION_BOOST
            } else {
                base_score
            };
            let snippet = truncate_chars(&doc.body, 160);
            Some(HybridSearchHit {
                doc_id,
                kind: doc.kind.clone(),
                project: doc.project.clone(),
                title: doc.title.clone(),
                snippet,
                rrf_score,
                kept_decision_boosted: boosted,
            })
        })
        .collect();

    hits.sort_by(|a, b| {
        b.rrf_score
            .total_cmp(&a.rrf_score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    hits.truncate(limit);
    hits
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
