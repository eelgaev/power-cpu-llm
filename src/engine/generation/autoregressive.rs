//! Token-by-token generation for autoregressive models (Gemma 4): the prompt
//! is prefilled with the causal encoder in chunks; each step then samples one
//! token from the logits of the last position and appends it with a one-token
//! causal pass. Every token is a `Commit` event, so completion assembly,
//! output parsing and streaming are shared with diffusion generation.
use super::{EncodeKind, Error, Event, FinishReason, GenerationConfig, Output, Sampling, Usage};
use crate::engine::assistant::Drafter;
use crate::engine::text::{EncoderCache, ReferenceText};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Prefill,
    Generate,
    Finished,
}

pub(super) struct ArRunner<'r, 'a> {
    runtime: &'r ReferenceText<'a>,
    pub(super) cache: EncoderCache<'a>,
    prompt: Vec<u32>,
    cursor: usize,
    config: GenerationConfig,
    rng: ChaCha8Rng,
    /// Final-normed hidden row of the last encoded position.
    last: Option<Vec<f32>>,
    pub(super) output: Output,
    phase: Phase,
    /// Speculative decoding: the drafter and the most tokens it drafts per
    /// verification pass.
    drafter: Option<(&'r Drafter<'a>, usize)>,
    /// Tokens accepted by a verification pass, committed one per `advance`.
    accepted: VecDeque<u32>,
    pub(super) drafted: usize,
    pub(super) drafts_accepted: usize,
    /// Wall time drafting and verifying, and verification passes.
    pub(super) draft_time: std::time::Duration,
    pub(super) verify_time: std::time::Duration,
    pub(super) verify_passes: usize,
}

impl<'r, 'a> ArRunner<'r, 'a> {
    pub(super) fn new(
        runtime: &'r ReferenceText<'a>,
        prompt: &[u32],
        config: GenerationConfig,
    ) -> Result<Self, Error> {
        let spec = runtime.specification();
        let s = &config.sampling;
        if prompt.is_empty()
            || config.encoder_chunk_tokens == 0
            || config.max_context_tokens == 0
            || !(s.temperature >= 0.0 && s.temperature.is_finite())
            || !(s.top_p > 0.0 && s.top_p <= 1.0)
            || !s.presence_penalty.is_finite()
            || !s.frequency_penalty.is_finite()
            || prompt
                .iter()
                .chain(&config.eos_ids)
                .any(|&t| t as usize >= spec.vocabulary)
        {
            return Err(Error::InvalidConfig("prompt/EOS/chunk/sampling"));
        }
        let limit = config.max_context_tokens.min(spec.context);
        if prompt
            .len()
            .checked_add(config.max_new_tokens)
            .is_none_or(|n| n > limit)
        {
            return Err(Error::ContextLength {
                prompt_tokens: prompt.len(),
                reserved_output_tokens: config.max_new_tokens,
                limit,
            });
        }
        // One-position "canvases": the same capacity check as diffusion.
        runtime.generation_capacity(
            prompt.len(),
            1,
            config.max_new_tokens,
            config.encoder_chunk_tokens,
        )?;
        let cache = runtime.new_cache()?;
        let mut output = Output {
            tokens: Vec::new(),
            finish_reason: None,
            usage: Usage {
                prompt_tokens: prompt.len(),
                ..Usage::default()
            },
        };
        output
            .tokens
            .try_reserve_exact(config.max_new_tokens)
            .map_err(|_| Error::ResourceLimit)?;
        let zero = config.max_new_tokens == 0;
        let mut runner = Self {
            runtime,
            cache,
            prompt: prompt.to_vec(),
            cursor: 0,
            rng: ChaCha8Rng::seed_from_u64(config.seed),
            config,
            last: None,
            output,
            phase: Phase::Prefill,
            drafter: None,
            accepted: VecDeque::new(),
            drafted: 0,
            drafts_accepted: 0,
            draft_time: std::time::Duration::ZERO,
            verify_time: std::time::Duration::ZERO,
            verify_passes: 0,
        };
        if zero {
            runner.finish(FinishReason::Length);
        }
        Ok(runner)
    }

    /// Speculative decoding with `drafter`, at most `max_draft` (>= 1)
    /// tokens per verification pass. Every committed token is still sampled
    /// from the target's logits at its own position, with one draw each, so
    /// the output is the same as without a drafter (up to the rounding of a
    /// multi-position pass on the approximate backends).
    pub(super) fn set_drafter(&mut self, drafter: &'r Drafter<'a>, max_draft: usize) {
        self.drafter = (max_draft > 0).then_some((drafter, max_draft));
    }

    pub(super) fn is_finished(&self) -> bool {
        self.phase == Phase::Finished
    }

    pub(super) fn finish(&mut self, reason: FinishReason) {
        self.output.finish_reason = Some(reason);
        self.phase = Phase::Finished;
        self.last = None;
        self.accepted.clear();
    }

    pub(super) fn advance(&mut self) -> Result<Event, Error> {
        match self.advance_inner() {
            Ok(event) => Ok(event),
            Err(error) => {
                if self.phase != Phase::Finished {
                    self.finish(FinishReason::Failed);
                }
                Err(error)
            }
        }
    }

    fn advance_inner(&mut self) -> Result<Event, Error> {
        match self.phase {
            Phase::Finished => Err(Error::Finished),
            Phase::Prefill => {
                let end = (self.cursor + self.config.encoder_chunk_tokens).min(self.prompt.len());
                let hidden = self
                    .runtime
                    .encode(&self.prompt[self.cursor..end], &mut self.cache)?;
                self.last = hidden.into_iter().last();
                self.output.usage.encoder_passes += 1;
                let tokens = end - self.cursor;
                self.cursor = end;
                if self.cursor == self.prompt.len() {
                    self.phase = Phase::Generate;
                }
                Ok(Event::Encoded {
                    kind: EncodeKind::Prompt,
                    tokens,
                    cached_tokens: self.cache.total_tokens(),
                })
            }
            Phase::Generate => {
                if let Some(token) = self.accepted.pop_front() {
                    return Ok(self.commit(token));
                }
                if let (Some((drafter, max_draft)), Some(&previous)) =
                    (self.drafter, self.output.tokens.last())
                {
                    return self.speculate(drafter, max_draft, previous);
                }
                // Append the previous token first (none for the first step).
                if let Some(&previous) = self.output.tokens.last() {
                    let hidden = self.runtime.encode(&[previous], &mut self.cache)?;
                    self.last = hidden.into_iter().last();
                    self.output.usage.encoder_passes += 1;
                }
                // Kept: a drafter's next step starts from this row.
                let last = self
                    .last
                    .clone()
                    .ok_or(Error::Contract("missing last hidden row"))?;
                let logits = self.runtime.logits(&[last])?;
                let sampling = &self.config.sampling;
                let logits = penalized(&logits, sampling, [&self.output.tokens, &[]]);
                let token = sample(&logits, sampling, &mut self.rng)?;
                Ok(self.commit(token))
            }
        }
    }

    fn commit(&mut self, token: u32) -> Event {
        self.output.tokens.push(token);
        self.output.usage.completion_tokens += 1;
        self.output.usage.decoder_passes += 1;
        let index = self.output.tokens.len() - 1;
        let finish = if self.config.eos_ids.contains(&token) {
            Some(FinishReason::Eos)
        } else if self.output.tokens.len() == self.config.max_new_tokens {
            Some(FinishReason::Length)
        } else {
            None
        };
        if let Some(reason) = finish {
            self.finish(reason);
        }
        Event::Commit {
            canvas_index: index,
            tokens: vec![token],
            finish_reason: finish,
        }
    }

    /// Drafts up to `max_draft` tokens after `previous` (committed, not yet
    /// encoded), verifies `[previous, drafts...]` in one target pass, keeps the
    /// positions whose input was right, and commits the first accepted token
    /// (the rest are queued).
    fn speculate(
        &mut self,
        drafter: &Drafter<'a>,
        max_draft: usize,
        previous: u32,
    ) -> Result<Event, Error> {
        let mut h = self
            .last
            .take()
            .ok_or(Error::Contract("missing last hidden row"))?;
        // The verification pass commits at most `drafts + 1` tokens.
        let budget = max_draft.min(self.config.max_new_tokens - self.output.tokens.len() - 1);
        let position = self.cache.total_tokens();
        let compute = self.runtime.compute();
        let started = std::time::Instant::now();
        let mut drafts = Vec::with_capacity(budget);
        let mut token = previous;
        for _ in 0..budget {
            let draft = drafter.step(&self.cache, token, &h, position, compute)?;
            token = draft.token;
            h = draft.hidden;
            drafts.push(token);
            if self.config.eos_ids.contains(&token) {
                break;
            }
        }
        self.drafted += drafts.len();
        self.draft_time += started.elapsed();
        let started = std::time::Instant::now();
        let mut inputs = Vec::with_capacity(drafts.len() + 1);
        inputs.push(previous);
        inputs.extend_from_slice(&drafts);
        let vocabulary = self.runtime.specification().vocabulary;
        let (runtime, sampling, rng, eos, history) = (
            self.runtime,
            &self.config.sampling,
            &mut self.rng,
            &self.config.eos_ids,
            &self.output.tokens,
        );
        let mut accepted = Vec::with_capacity(inputs.len());
        let hidden = self
            .runtime
            .encode_speculative(&inputs, &mut self.cache, &mut |rows| {
                let logits = runtime.logits(rows)?;
                for (i, row) in logits.chunks_exact(vocabulary).enumerate() {
                    // Row i follows the committed tokens and drafts[..i].
                    let row = penalized(row, sampling, [history, &drafts[..i]]);
                    let token = sample(&row, sampling, rng)
                        .map_err(|_| crate::engine::operators::Error::Parameter("sampling"))?;
                    accepted.push(token);
                    // Row i + 1 is valid only if this row's token is the draft it
                    // was computed for.
                    if drafts.get(i) != Some(&token) || eos.contains(&token) {
                        break;
                    }
                }
                Ok(accepted.len())
            })?;
        self.output.usage.encoder_passes += 1;
        self.verify_time += started.elapsed();
        self.verify_passes += 1;
        self.drafts_accepted += accepted.len() - 1;
        self.last = hidden.into_iter().nth(accepted.len() - 1);
        let first = accepted[0];
        self.accepted.extend(&accepted[1..]);
        Ok(self.commit(first))
    }
}

/// A logit and its token id, ordered best first as `sample`'s `by_score`
/// (higher logit, then lower id): `a < b` means `a` ranks before `b`, so a
/// max-heap keeps the worst of its entries on top.
#[derive(Clone, Copy)]
struct Ranked(f32, usize);
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.total_cmp(&self.0).then(self.1.cmp(&other.1))
    }
}

/// `logits` with OpenAI's presence and frequency penalties applied for the
/// tokens generated so far (`history`, in two parts); borrowed unchanged when
/// both penalties are 0.
pub(super) fn penalized<'l>(
    logits: &'l [f32],
    s: &Sampling,
    history: [&[u32]; 2],
) -> std::borrow::Cow<'l, [f32]> {
    if (s.presence_penalty == 0.0 && s.frequency_penalty == 0.0)
        || history.iter().all(|part| part.is_empty())
    {
        return std::borrow::Cow::Borrowed(logits);
    }
    let mut counts = std::collections::HashMap::<u32, u32>::new();
    for &token in history.iter().flat_map(|part| part.iter()) {
        *counts.entry(token).or_default() += 1;
    }
    let mut out = logits.to_vec();
    for (token, count) in counts {
        if let Some(logit) = out.get_mut(token as usize) {
            *logit -= s.presence_penalty + s.frequency_penalty * count as f32;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Temperature, then top-k, then top-p (nucleus) over the softcapped logits;
/// temperature 0 is greedy (lowest ID on ties). One uniform draw per token.
pub(super) fn sample(logits: &[f32], s: &Sampling, rng: &mut ChaCha8Rng) -> Result<u32, Error> {
    if logits.is_empty() || logits.iter().any(|x| !x.is_finite()) {
        return Err(Error::Contract("invalid logits"));
    }
    let by_score = |a: &usize, b: &usize| logits[*b].total_cmp(&logits[*a]).then(a.cmp(b));
    if s.temperature == 0.0 || s.top_k == 1 {
        let best = (0..logits.len()).min_by(by_score).expect("non-empty");
        return Ok(best as u32);
    }
    let k = if s.top_k == 0 {
        logits.len()
    } else {
        s.top_k.min(logits.len())
    };
    // The k best under the strict order `by_score` (a unique set), found in
    // one pass: a candidate enters only if it beats the current k-th best.
    let mut order: Vec<usize> = if k < logits.len() {
        let mut heap = std::collections::BinaryHeap::with_capacity(k + 1);
        for (i, &logit) in logits.iter().enumerate() {
            if heap.len() < k {
                heap.push(Ranked(logit, i));
            } else if heap.peek().is_some_and(|w: &Ranked| Ranked(logit, i) < *w) {
                heap.pop();
                heap.push(Ranked(logit, i));
            }
        }
        heap.into_iter().map(|r| r.1).collect()
    } else {
        (0..logits.len()).collect()
    };
    order.sort_by(by_score);
    let max = f64::from(logits[order[0]]) / f64::from(s.temperature);
    let weights: Vec<f64> = order
        .iter()
        .map(|&i| crate::libm::exp(f64::from(logits[i]) / f64::from(s.temperature) - max))
        .collect();
    let total: f64 = weights.iter().sum();
    // Smallest prefix whose probability mass reaches top_p (at least one token).
    let mut kept = 0;
    let mut mass = 0.0;
    while kept < weights.len() {
        mass += weights[kept];
        kept += 1;
        if mass / total >= f64::from(s.top_p) {
            break;
        }
    }
    let draw = rng.random::<f64>() * mass;
    let mut cumulative = 0.0;
    for (i, w) in weights[..kept].iter().enumerate() {
        cumulative += w;
        if draw < cumulative {
            return Ok(order[i] as u32);
        }
    }
    Ok(order[kept - 1] as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one-pass top-k selection keeps exactly the tokens (and draws) of
    /// the earlier full selection, ties included.
    #[test]
    fn heap_top_k_matches_full_selection() {
        fn sample_before_heap(
            logits: &[f32],
            s: &Sampling,
            rng: &mut ChaCha8Rng,
        ) -> Result<u32, Error> {
            if logits.is_empty() || logits.iter().any(|x| !x.is_finite()) {
                return Err(Error::Contract("invalid logits"));
            }
            let by_score = |a: &usize, b: &usize| logits[*b].total_cmp(&logits[*a]).then(a.cmp(b));
            if s.temperature == 0.0 || s.top_k == 1 {
                let best = (0..logits.len()).min_by(by_score).expect("non-empty");
                return Ok(best as u32);
            }
            let k = if s.top_k == 0 {
                logits.len()
            } else {
                s.top_k.min(logits.len())
            };
            let mut order: Vec<usize> = (0..logits.len()).collect();
            if k < order.len() {
                order.select_nth_unstable_by(k - 1, by_score);
                order.truncate(k);
            }
            order.sort_by(by_score);
            let max = f64::from(logits[order[0]]) / f64::from(s.temperature);
            let weights: Vec<f64> = order
                .iter()
                .map(|&i| crate::libm::exp(f64::from(logits[i]) / f64::from(s.temperature) - max))
                .collect();
            let total: f64 = weights.iter().sum();
            // Smallest prefix whose probability mass reaches top_p (at least one token).
            let mut kept = 0;
            let mut mass = 0.0;
            while kept < weights.len() {
                mass += weights[kept];
                kept += 1;
                if mass / total >= f64::from(s.top_p) {
                    break;
                }
            }
            let draw = rng.random::<f64>() * mass;
            let mut cumulative = 0.0;
            for (i, w) in weights[..kept].iter().enumerate() {
                cumulative += w;
                if draw < cumulative {
                    return Ok(order[i] as u32);
                }
            }
            Ok(order[kept - 1] as u32)
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..40 {
            // Coarse values: many exact ties.
            let n = 50 + (next() % 3000) as usize;
            let logits: Vec<f32> = (0..n).map(|_| (next() % 41) as f32 * 0.25 - 5.0).collect();
            for top_k in [0, 1, 2, 7, 64, n - 1, n, n + 5] {
                for top_p in [1.0, 0.9, 0.3] {
                    let s = Sampling {
                        temperature: 0.8,
                        top_k,
                        top_p,
                        ..Sampling::default()
                    };
                    let mut a = ChaCha8Rng::seed_from_u64(case);
                    let mut b = ChaCha8Rng::seed_from_u64(case);
                    for _ in 0..5 {
                        assert_eq!(
                            sample(&logits, &s, &mut a).unwrap(),
                            sample_before_heap(&logits, &s, &mut b).unwrap(),
                            "case {case} n {n} top_k {top_k} top_p {top_p}"
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn penalties_follow_openai_and_are_off_at_zero() {
        let logits = [1.0f32, 2.0, 3.0];
        let off = Sampling::default();
        assert!(matches!(
            penalized(&logits, &off, [&[2, 2], &[1]]),
            std::borrow::Cow::Borrowed(_)
        ));
        let s = Sampling {
            presence_penalty: 0.5,
            frequency_penalty: 0.25,
            ..Sampling::default()
        };
        // Token 2 twice (once committed, once drafted), token 1 once, token 0 never.
        let out = penalized(&logits, &s, [&[2, 1], &[2]]);
        assert_eq!(&*out, &[1.0, 2.0 - 0.75, 3.0 - 1.0]);
        assert!(matches!(
            penalized(&logits, &s, [&[], &[]]),
            std::borrow::Cow::Borrowed(_)
        ));
    }
    #[test]
    fn sampling_is_greedy_at_zero_temperature_and_respects_top_k_top_p() {
        let logits = [0.0f32, 3.0, 2.9, -1.0, 3.0];
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let greedy = Sampling {
            temperature: 0.0,
            top_k: 64,
            top_p: 1.0,
            ..Sampling::default()
        };
        assert_eq!(sample(&logits, &greedy, &mut rng).unwrap(), 1); // tie -> lower ID
        let top1 = Sampling {
            temperature: 1.0,
            top_k: 1,
            top_p: 1.0,
            ..Sampling::default()
        };
        assert_eq!(sample(&logits, &top1, &mut rng).unwrap(), 1);
        // top_k 2 keeps IDs 1 and 4 (equal scores); never anything else.
        let k2 = Sampling {
            temperature: 1.0,
            top_k: 2,
            top_p: 1.0,
            ..Sampling::default()
        };
        for _ in 0..200 {
            assert!(matches!(sample(&logits, &k2, &mut rng).unwrap(), 1 | 4));
        }
        // A tiny top_p keeps only the single best token.
        let p = Sampling {
            temperature: 1.0,
            top_k: 0,
            top_p: 1e-6,
            ..Sampling::default()
        };
        for _ in 0..50 {
            assert_eq!(sample(&logits, &p, &mut rng).unwrap(), 1);
        }
        // Same seed, same draws.
        let s = Sampling::default();
        let a: Vec<u32> = {
            let mut r = ChaCha8Rng::seed_from_u64(9);
            (0..20)
                .map(|_| sample(&logits, &s, &mut r).unwrap())
                .collect()
        };
        let b: Vec<u32> = {
            let mut r = ChaCha8Rng::seed_from_u64(9);
            (0..20)
                .map(|_| sample(&logits, &s, &mut r).unwrap())
                .collect()
        };
        assert_eq!(a, b);
        assert!(sample(&[f32::NAN], &s, &mut rng).is_err());
    }
}
