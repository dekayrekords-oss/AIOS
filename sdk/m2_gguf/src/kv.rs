//! Explicit three-zone KV cache over caller-owned scratch.
//!
//! Zone 1 (`Pinned`) holds the system prompt, Zone 2 (`Delta`) is a ring fed
//! by context deltas, Zone 3 (`Ephemeral`) holds the current turn and is reset
//! between requests. Every zone needs `layers * capacity * kv_dim` floats for
//! both K and V. No allocation happens here: `copy_within` gives memmove
//! semantics when a sequence is removed from a wrapped ring.

use crate::error::Error;
use crate::gguf::ModelConfig;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Zone {
    /// Zone 1: pinned system prompt, never evicted by generation.
    Pinned,
    /// Zone 2: delta ring, oldest token overwritten once full.
    Delta,
    /// Zone 3: ephemeral current turn, reset after each response.
    Ephemeral,
}

/// One zone's K/V storage for all layers.
#[derive(Debug)]
pub struct ZoneBuf<'a> {
    k: &'a mut [f32],
    v: &'a mut [f32],
    layers: usize,
    cap: usize,
    dim: usize,
    len: usize,
    start: usize,
    evictions: u64,
}

impl<'a> ZoneBuf<'a> {
    pub fn new(
        k: &'a mut [f32],
        v: &'a mut [f32],
        layers: usize,
        cap: usize,
        dim: usize,
    ) -> Result<Self, Error> {
        let rows = layers
            .checked_mul(cap)
            .ok_or(Error::Overflow)?
            .checked_mul(dim)
            .ok_or(Error::Overflow)?;
        if cap == 0 || dim == 0 || layers == 0 {
            return Err(Error::BufferTooSmall);
        }
        if k.len() < rows || v.len() < rows {
            return Err(Error::BufferTooSmall);
        }
        Ok(Self {
            k,
            v,
            layers,
            cap,
            dim,
            len: 0,
            start: 0,
            evictions: 0,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// `zone_reset`: forget every token without touching the caller's buffers.
    pub fn reset(&mut self) {
        self.len = 0;
        self.start = 0;
    }

    /// Clear all caller-provided rows, including evicted rows and any spare
    /// capacity, before a scratch slot is transferred to a new request.
    fn retire(&mut self) {
        self.k.fill(0.0);
        self.v.fill(0.0);
        core::hint::black_box(&*self.k);
        core::hint::black_box(&*self.v);
        self.reset();
        self.evictions = 0;
    }


    fn physical(&self, logical: usize) -> usize {
        (self.start + logical) % self.cap
    }

    fn offset(&self, layer: usize, logical: usize) -> Result<usize, Error> {
        if layer >= self.layers || logical >= self.len {
            return Err(Error::ShapeMismatch);
        }
        let row = layer * self.cap + self.physical(logical);
        row.checked_mul(self.dim).ok_or(Error::Overflow)
    }

    /// Append one layer's K/V row. Returns the logical index of the new token.
    pub fn push(&mut self, layer: usize, k: &[f32], v: &[f32]) -> Result<usize, Error> {
        if layer >= self.layers || k.len() < self.dim || v.len() < self.dim {
            return Err(Error::BufferTooSmall);
        }
        let logical = self.len;
        let physical = self.physical(logical);
        let off = (layer * self.cap + physical)
            .checked_mul(self.dim)
            .ok_or(Error::Overflow)?;
        self.k[off..off + self.dim].copy_from_slice(&k[..self.dim]);
        self.v[off..off + self.dim].copy_from_slice(&v[..self.dim]);
        if self.len < self.cap {
            self.len += 1;
        } else {
            self.start = (self.start + 1) % self.cap;
            self.evictions += 1;
        }
        Ok(logical)
    }

    /// Reserve one logical token across all layers without writing any row.
    /// The caller then writes every layer with [`Self::write`]. This keeps
    /// `len()` a token count instead of counting one token per layer.
    pub fn begin_token(&mut self) -> Result<(), Error> {
        if self.cap == 0 {
            return Err(Error::BufferTooSmall);
        }
        if self.len < self.cap {
            self.len += 1;
        } else {
            self.start = (self.start + 1) % self.cap;
            self.evictions += 1;
        }
        Ok(())
    }

    /// Write the current logical token's row for one layer. Does not change
    /// `len()`; [`Self::begin_token`] did that once for the whole token.
    pub fn write(&mut self, layer: usize, k: &[f32], v: &[f32]) -> Result<(), Error> {
        if layer >= self.layers || self.len == 0 || k.len() < self.dim || v.len() < self.dim {
            return Err(Error::BufferTooSmall);
        }
        let logical = self.len - 1;
        let off = self.offset(layer, logical)?;
        self.k[off..off + self.dim].copy_from_slice(&k[..self.dim]);
        self.v[off..off + self.dim].copy_from_slice(&v[..self.dim]);
        Ok(())
    }

    pub fn row(&self, layer: usize, logical: usize) -> Result<(&[f32], &[f32]), Error> {
        let off = self.offset(layer, logical)?;
        Ok((&self.k[off..off + self.dim], &self.v[off..off + self.dim]))
    }

    /// `seq_rm`: remove `count` contiguous logical tokens starting at `first`.
    pub fn seq_rm(&mut self, first: usize, count: usize) -> Result<(), Error> {
        let end = first.checked_add(count).ok_or(Error::Overflow)?;
        if end > self.len {
            return Err(Error::ShapeMismatch);
        }
        if count == 0 {
            return Ok(());
        }
        for layer in 0..self.layers {
            let base = layer * self.cap * self.dim;
            for logical in end..self.len {
                let src_phys = self.physical(logical);
                let dst_phys = self.physical(logical - count);
                let src = base + src_phys * self.dim;
                let dst = base + dst_phys * self.dim;
                self.k.copy_within(src..src + self.dim, dst);
                self.v.copy_within(src..src + self.dim, dst);
            }
        }
        self.len -= count;
        Ok(())
    }
}

/// All three zones plus the geometry they were sized for.
#[derive(Debug)]
pub struct KvCache<'a> {
    pub pinned: ZoneBuf<'a>,
    pub delta: ZoneBuf<'a>,
    pub ephemeral: ZoneBuf<'a>,
    layers: usize,
    promotions: u64,
}

impl<'a> KvCache<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: &ModelConfig,
        pinned_k: &'a mut [f32],
        pinned_v: &'a mut [f32],
        delta_k: &'a mut [f32],
        delta_v: &'a mut [f32],
        ephemeral_k: &'a mut [f32],
        ephemeral_v: &'a mut [f32],
        pinned_cap: usize,
        delta_cap: usize,
        ephemeral_cap: usize,
    ) -> Result<Self, Error> {
        let dim = cfg.kv_dim();
        Ok(Self {
            pinned: ZoneBuf::new(pinned_k, pinned_v, cfg.layers, pinned_cap, dim)?,
            delta: ZoneBuf::new(delta_k, delta_v, cfg.layers, delta_cap, dim)?,
            ephemeral: ZoneBuf::new(ephemeral_k, ephemeral_v, cfg.layers, ephemeral_cap, dim)?,
            layers: cfg.layers,
            promotions: 0,
        })
    }

    pub fn zone(&self, zone: Zone) -> &ZoneBuf<'a> {
        match zone {
            Zone::Pinned => &self.pinned,
            Zone::Delta => &self.delta,
            Zone::Ephemeral => &self.ephemeral,
        }
    }

    pub fn zone_mut(&mut self, zone: Zone) -> &mut ZoneBuf<'a> {
        match zone {
            Zone::Pinned => &mut self.pinned,
            Zone::Delta => &mut self.delta,
            Zone::Ephemeral => &mut self.ephemeral,
        }
    }

    pub fn append(
        &mut self,
        zone: Zone,
        layer: usize,
        k: &[f32],
        v: &[f32],
    ) -> Result<usize, Error> {
        self.zone_mut(zone).push(layer, k, v)
    }

    /// Reserve one logical token in `zone` before writing its per-layer rows.
    pub fn begin_token(&mut self, zone: Zone) -> Result<(), Error> {
        self.zone_mut(zone).begin_token()
    }

    /// Write one layer of the token most recently reserved by `begin_token`.
    pub fn write_layer(
        &mut self,
        zone: Zone,
        layer: usize,
        k: &[f32],
        v: &[f32],
    ) -> Result<(), Error> {
        self.zone_mut(zone).write(layer, k, v)
    }

    pub fn zone_reset(&mut self, zone: Zone) {
        self.zone_mut(zone).reset();
    }

    /// Revoke logical membership and clear every backing row. This is a
    /// request boundary, not an ordinary positional reset.
    pub fn retire_request(&mut self) {
        self.pinned.retire();
        self.delta.retire();
        self.ephemeral.retire();
        self.promotions = 0;
    }

    pub fn seq_rm(&mut self, zone: Zone, first: usize, count: usize) -> Result<(), Error> {
        self.zone_mut(zone).seq_rm(first, count)
    }

    pub fn total_tokens(&self) -> usize {
        self.pinned.len() + self.delta.len() + self.ephemeral.len()
    }

    pub fn layers(&self) -> usize {
        self.layers
    }

    pub fn promotions(&self) -> u64 {
        self.promotions
    }

    pub fn evictions(&self) -> u64 {
        self.pinned.evictions() + self.delta.evictions() + self.ephemeral.evictions()
    }

    /// Promote one warm delta token into the hot pinned zone and remove it
    /// from the warm ring. The row data is copied for every transformer layer.
    pub fn promote_delta_to_pinned(&mut self, logical: usize) -> Result<(), Error> {
        if logical >= self.delta.len() {
            return Err(Error::ShapeMismatch);
        }
        let (pinned, delta) = (&mut self.pinned, &mut self.delta);
        pinned.begin_token()?;
        for layer in 0..self.layers {
            let (k, v) = delta.row(layer, logical)?;
            pinned.write(layer, k, v)?;
        }
        delta.seq_rm(logical, 1)?;
        self.promotions += 1;
        Ok(())
    }
}
