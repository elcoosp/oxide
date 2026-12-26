//! §11 L0 response cache for the production server.
//!
//! The request pipeline had no response cache: every request re-ran the
//! loader + render even for a `static` route. §11.1 defines L0 as "full
//! response (HTML, headers, tags) — Rust, no JS on hit", and §21 targets
//! "L0 cache hit p99 < 1 ms server time". This module is that layer.
//!
//! ## Why nonce substitution
//!
//! A rendered HTML body embeds a per-request CSP nonce: the boot `<script>`
//! tag and any deferred-boundary swapper carry `nonce="<hash of request id>"`,
//! and the response's `Content-Security-Policy` header carries the same value.
//! If a cached body carried request A's nonce, serving it to request B would
//! block its scripts (the CSP header would name a different nonce).
//!
//! The cache therefore stores bodies with a **sentinel** in place of the
//! nonce, and substitutes the live request's nonce on serve. The header set
//! is stored without `content-security-policy` (the pipeline re-derives it
//! per request in `finish_response`).
//!
//! ## Scope
//!
//! Only responses that are safe to share are cached:
//! - method `GET`, status `200`
//! - the route's `render_mode` is `static` or `isr` (a `dynamic` route may
//!   depend on cookies/headers the key does not capture)
//! - the load set no `set-cookie` (a response that varies per user)
//!
//! A hit is served only while fresh; SWR / stale serving is a follow-up that
//! needs the background-revalidation task from §11.3.

use oxide_fw_cache::{CacheHandler, Entry, Policy};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The sentinel written into a cached body where the live CSP nonce goes.
pub const NONCE_SENTINEL: &str = "__OXIDE_L0_NONCE__";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The unix-seconds clock the conditional seam's `Date` header rides
/// (`serve_entry` takes the value, so the decision stays testable).
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The L0 layer: a cache handler plus the per-build key salt and default policy.
pub struct L0Cache {
    handler: Arc<dyn CacheHandler>,
    build_id: String,
    ttl: Duration,
}

/// One `L0Cache::put` call: the response body, its metadata, and the tags
/// to invalidate on.
///
/// Bundled as a struct so the seven positional arguments become named
/// fields at every call site. Test-only (the `L0Cache` write path in
/// production goes through the pipeline's cache tiers, not this method).
#[cfg(test)]
pub struct L0Put<'a> {
    pub route: &'a str,
    pub params: &'a str,
    pub vary: &'a str,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub tags: Vec<String>,
}

impl L0Cache {
    pub fn new(handler: Arc<dyn CacheHandler>, build_id: impl Into<String>, ttl: Duration) -> Self {
        Self {
            handler,
            build_id: build_id.into(),
            ttl,
        }
    }

    /// Build the canonical key for a route + params + Vary dimensions (§11.2).
    /// P-04: hashes borrowed parts directly — no intermediate `String` clones.
    fn key(&self, route: &str, params: &str, vary: &str) -> String {
        // V2-B05 integration (this diff): the L0 key adopts the cache crate's
        // `KeyStr` hash — the first 32 hex chars of the blake3 digest the
        // canonical spelling hashes — replacing the 64-char canonical string.
        // Put and get sides share this one builder, so a mixed-format cache
        // cannot arise at runtime; a stale `dist/server/l0-seed.json` from a
        // pre-B05 build carries old-format keys and is cleared by a rebuild or
        // `oxide cache clear` (see docs/deviations.md).
        oxide_fw_cache::key_of("L0", route, params, vary, &self.build_id).to_string()
    }

    /// Look up a fresh cached response for `route`. Returns `None` on a miss
    /// or a stale entry (stale-serving is a follow-up).
    /// Look up a cached response. PERF-04: returns a fresh hit, or a **stale**
    /// hit within the SWR window (the caller serves it and revalidates in the
    /// background). Past the SWR window the entry is a miss. The `ETag` is
    /// surfaced so the caller can answer a conditional request with 304.
    pub async fn get(&self, route: &str, params: &str, vary: &str) -> Option<CachedResponse> {
        let key = self.key(route, params, vary);
        // P-03: fetch the shared `Arc<Entry>` — a hot hit no longer copies the
        // body out of the memory tier.
        let entry = self.handler.get_arc(&key).await.ok()??;
        let now = now_ms();
        if now > entry.stale_until() {
            return None; // beyond TTL + SWR
        }
        let stale = !entry.is_fresh(now);
        Self::envelope_ok(&entry)?;
        Some(CachedResponse { entry, stale })
    }

    /// V2-F12: the brownout lookup — the same read with the SWR bound
    /// extended to `staleCeiling` × TTL (the spec's `Stale` level grant:
    /// "the L0 lookup may serve entries past their SWR window (up to
    /// `brownout.staleCeiling`, default 10x TTL) with
    /// `warning: 110 - \"Response is Stale\"`, while a single-flight
    /// regeneration proceeds"). The caller passes the ceiling as an
    /// integer percent (100 × multiplier) so the bound math stays exact
    /// under the zero-cast lints policy; the served entry is flagged
    /// `stale` so the caller's existing SWR regeneration flow (the
    /// background invalidate) proceeds unchanged.
    pub async fn get_brownout(
        &self,
        route: &str,
        params: &str,
        vary: &str,
        ceiling_pct: u64,
    ) -> Option<CachedResponse> {
        let key = self.key(route, params, vary);
        let entry = self.handler.get_arc(&key).await.ok()??;
        let now = now_ms();
        // The brownout bound: `stored_at + TTL × ceiling`, computed in
        // u128 so no side overflows and no cast truncates (the
        // `exit_ratio_pct` precedent).
        let ttl_ms = u128::from(entry.fresh_until().saturating_sub(entry.stored_at));
        let bound = u128::from(entry.stored_at) + ttl_ms * u128::from(ceiling_pct) / 100;
        if u128::from(now) > bound {
            return None;
        }
        Self::envelope_ok(&entry)?;
        Some(CachedResponse { entry, stale: true })
    }

    /// PERF-L0 (readiness): an envelope entry stores a `seg_count` of 0 for a
    /// body WITHOUT sentinels only when it went through `encode_segments`,
    /// which returns None for plain bodies — so a 0 count cannot occur.
    /// Belt and braces: treat a 0 count as corrupt and skip the entry.
    /// `None` on the corrupt shape, `Some(())` to continue.
    fn envelope_ok(entry: &Entry) -> Option<()> {
        if entry.body.starts_with(L0_ENV_MAGIC) && seg_count_of(&entry.body) == 0 {
            return None;
        }
        Some(())
    }

    /// Store a response. The caller passes the body with [`NONCE_SENTINEL`] in
    /// place of the live nonce, and a header set without the CSP header.
    ///
    /// The argument set is bundled into [`L0Put`] so the call site reads as a
    /// named shape rather than seven positional values — clippy's
    /// `too_many_arguments` lint fires at 8; the struct makes the contract
    /// visible at every call site and prevents argument-order mistakes
    /// (`status` vs `tags` both being small integers-ish).
    #[cfg(test)]
    pub async fn put(&self, req: L0Put<'_>) {
        let key = self.key(req.route, req.params, req.vary);
        let entry = self.make_entry(req.status, req.headers, req.body, req.tags);
        let _ = self.handler.set(&key, entry).await;
    }

    /// PERF-04: build the cache `Entry` without storing it. The single-flight
    /// owner builds it once, stores it, and broadcasts the same `Arc` to
    /// followers.
    ///
    /// PERF-L0 (readiness): a sentineled body is stored as the SEGMENT
    /// ENVELOPE ([`encode_segments`]) — one independent zstd frame per
    /// sentinel-split segment — so a compressed hit reuses the frames and
    /// never re-compresses the page. Plain bodies (no nonce) stay plain.
    ///
    /// §V2-F04 item 3: `set-cookie` (and the per-request CSP nonce header)
    /// never enter the stored entry — a hit re-serves the body with the
    /// live request's nonce, and a cookie belongs to the response that
    /// produced it.
    #[must_use]
    pub fn make_entry(
        &self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        tags: Vec<String>,
    ) -> Entry {
        let body = encode_segments(&body).unwrap_or(body);
        // V2-F55: the etag is the RFC-shaped weak form — the exact value
        // the responses serve as the `ETag` header — so a conforming
        // client's echo matches the canonical conditional comparison
        // verbatim, and the stage no longer re-formats a bare digest.
        let etag = {
            let mut h = blake3::Hasher::new();
            h.update(&body);
            format!("W/\"{}\"", &h.finalize().to_hex()[..16])
        };
        let stored_at = now_ms();
        let mut stored: Vec<(String, String)> = headers
            .into_iter()
            // §V2-F04 item 3: `set-cookie` is never stored — a minted
            // experiment identity (or a loader cookie) belongs to the
            // response that produced it, not to every later hit. The
            // render path already refuses to store a cookie-setting
            // response; this strip is the belt-and-braces for the
            // other make_entry call sites.
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("content-security-policy")
                    && !k.eq_ignore_ascii_case("set-cookie")
            })
            .collect();
        // V2-F55: the IMS-only re-check needs a `Last-Modified` referent —
        // the generated store time (IMF-fixdate) when the render set none.
        // A stored header wins: the generated value only fills the gap
        // (the F54 serving half's one-header-per-name rule).
        if !stored
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
        {
            stored.push((
                "last-modified".to_string(),
                oxide_fw_cache::http_date(stored_at / 1000),
            ));
        }
        Entry {
            body,
            status,
            headers: stored,
            tags,
            policy: Policy {
                ttl: self.ttl,
                swr: Some(
                    self.ttl
                        .saturating_mul(5)
                        .max(std::time::Duration::from_secs(60)),
                ),
                stale_if_error: None,
                soft_tags: true,
            },
            stored_at,
            etag,
        }
    }

    /// PERF-04: store a pre-built entry under its canonical key.
    pub async fn store_entry(&self, key: &str, entry: Entry) {
        let _ = self.handler.set(key, entry).await;
    }

    /// PERF-04: the canonical L0 key for a (route, params, vary) triple — the
    /// single-flight key must match it exactly.
    #[cfg(test)]
    #[must_use]
    pub fn key_of(&self, route: &str, params: &str, vary: &str) -> String {
        self.key(route, params, vary)
    }

    /// PERF-04: the build id this cache scopes keys to.
    #[must_use]
    pub fn build_id(&self) -> &str {
        &self.build_id
    }

    /// PERF-04: seed an entry at an explicit key. Used by boot seeding,
    /// where the key was computed at build time. The body already carries the
    /// nonce sentinel. §10.2 step 5: `status` carries the adapter's
    /// error-status marker through the seed so a prerendered error page is
    /// served as a real 500 (was always 200).
    pub async fn seed_entry(&self, key: &str, body: Vec<u8>, status: u16) {
        let entry = self.make_entry(
            status,
            vec![(
                "content-type".to_string(),
                "text/html; charset=utf-8".to_string(),
            )],
            body,
            vec![],
        );
        let _ = self.handler.set(key, entry).await;
    }

    /// PERF-04: build the canonical L0 key without an `L0Cache` instance
    /// (the dispatch needs the single-flight key before it has the cache).
    #[must_use]
    pub fn key_for(route: &str, params: &str, vary: &str, build_id: &str) -> String {
        // V2-B05: the same `KeyStr` hash form as [`Self::key`] — the
        // single-flight key, the PPR shell key and the seed manifest keys all
        // ride this builder, so every consumer sees the 32-char form.
        oxide_fw_cache::key_of("L0", route, params, vary, build_id).to_string()
    }

    /// Invalidate one route's cached responses by tag (§11.3).
    pub async fn invalidate_tag(&self, tag: &str, soft: bool) -> usize {
        self.handler.invalidate_tag(tag, soft).await.unwrap_or(0)
    }

    /// `revalidate.path('/blog/a')` — same tag convention the cache tier
    /// uses (`path:<path>`), so entries tagged at put time with
    /// `path:<req_path>` are invalidated. Delegates through the
    /// `CacheHandler` so the L1/handler path is honoured too (BUG-01).
    pub async fn invalidate_path(&self, path: &str, soft: bool) -> usize {
        self.handler
            .invalidate_tag(&oxide_fw_cache::tiers::path_tag(path), soft)
            .await
            .unwrap_or(0)
    }
}

/// V2-E02 tail: fold the declared search dimension into the §11 L0 params
/// spelling. A route whose `page.server.ts` declares a `searchSchema` reads
/// its search as cache-key dimensions (§V2-E02; base spec §10.1 "search
/// params not declared as cache keys"), so the request's query pairs join
/// the path params in the key — `path&k=v` — and a search-carrying request
/// keys separately from the canonical (seeded) entry instead of colliding
/// with it.
///
/// `None` (no query) leaves the params spelling byte-identical: the
/// canonical request's key is exactly the pre-E02 key, so the PERF-04 seed
/// contract and every existing route's keys are untouched. `Some(dim)`
/// appends the dimension with the same `k=v` spelling the path pairs use
/// (`params.join("&")`; an empty params spelling is just the dimension).
#[must_use]
pub fn params_with_search_dimension(params: &str, search: Option<&str>) -> String {
    match search {
        None => params.to_string(),
        Some(dim) if dim.is_empty() => params.to_string(),
        Some(dim) if params.is_empty() => dim.to_string(),
        Some(dim) => format!("{params}&{dim}"),
    }
}

#[cfg(test)]
mod params_with_search_dimension_tests {
    use super::params_with_search_dimension;

    #[test]
    fn the_canonical_request_keeps_the_byte_identical_key() {
        assert_eq!(params_with_search_dimension("slug=a", None), "slug=a");
        assert_eq!(
            params_with_search_dimension("slug=a", Some("")),
            "slug=a",
            "an empty dimension is no dimension"
        );
    }

    #[test]
    fn a_search_carrying_request_keys_separately_from_the_canonical_one() {
        assert_eq!(
            params_with_search_dimension("slug=a", Some("page=2")),
            "slug=a&page=2"
        );
        // A static route with no path params keys the dimension alone.
        assert_eq!(params_with_search_dimension("", Some("page=2")), "page=2");
    }
}

/// A cached response ready to serve, with the nonce still a sentinel.
///
/// P-03: holds the shared `Arc<Entry>` (no body copy on a hit) and
/// materializes the live-nonce body in a single pass.
#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub entry: std::sync::Arc<Entry>,
    /// PERF-04: true when served within the SWR window past the TTL — the
    /// caller should trigger a background revalidation.
    pub stale: bool,
}

impl CachedResponse {
    #[must_use]
    pub fn status(&self) -> u16 {
        self.entry.status
    }
    /// Response headers with the CSP header removed (the live request's CSP is
    /// applied per request).
    #[must_use]
    pub fn headers(&self) -> Vec<(String, String)> {
        self.entry
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("content-security-policy"))
            .cloned()
            .collect()
    }
    /// PERF-04: the stored `ETag`, for a conditional-request 304.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.entry.etag
    }

    /// V2-F55: the conditional-request decision for this hit, through the
    /// cache crate's canonical seam — [`oxide_fw_cache::serve_entry`]
    /// composes the RFC 9110 §13 comparison (weak `If-None-Match` lists
    /// and `*` first, `If-Modified-Since` against the stored
    /// `Last-Modified` second) and the §15.4.5 validator set, so no host
    /// re-rolls the semantics (the duplication the F54 serving half's doc
    /// names the L0 stage as its evidence for).
    ///
    /// The [`oxide_fw_cache::ServeOutcome::NotModified`] arm IS the 304:
    /// its header set is the answer (the echoed `ETag`, the policy's
    /// `Cache-Control`, the `Date`, the stored `Last-Modified`). The
    /// `Full` arm's body is the STORED representation — the sentinel
    /// included — so a nonce pipeline materializes its own body over it:
    /// the dispatch stage's full-hit path composes its own response and
    /// consumes only the 304 arm. `now_secs` is unix seconds (the `Date`
    /// header's value), passed in so the decision stays deterministic for
    /// tests.
    #[must_use]
    pub fn serve_conditional(
        &self,
        req_headers: &[(String, String)],
        now_secs: u64,
    ) -> oxide_fw_cache::ServeOutcome {
        oxide_fw_cache::serve_entry(&self.entry, req_headers, now_secs)
    }

    /// Replace the nonce sentinel with `nonce` and build the final body in a
    /// single allocation (zero allocations when no sentinel is present).
    /// Understands BOTH plain sentineled bodies and the segment-compressed
    /// envelope ([`encode_segments`]).
    #[must_use]
    pub fn materialize(&self, nonce: &str) -> bytes::Bytes {
        materialize_entry_body(&self.entry, nonce)
    }

    /// PERF-L0 (readiness): build the FINAL COMPRESSED body for `nonce` from
    /// the segment envelope, reusing the stored frames byte-for-byte and
    /// compressing only the (tiny) nonce itself. Concatenated independent
    /// frames/members are a valid stream for both zstd and gzip, so the hit
    /// path costs a memcpy plus one ~20-byte compression — no re-compression
    /// of the page body, no decompress, no extra body copy. Returns `None`
    /// when the entry is not an envelope (caller falls back to
    /// [`Self::materialize`] + pipeline compression).
    #[must_use]
    pub fn materialize_compressed(&self, nonce: &str, enc: &str) -> Option<bytes::Bytes> {
        let body = &self.entry.body;
        if body.len() < L0_ENV_MAGIC.len() + 2 || &body[..L0_ENV_MAGIC.len()] != L0_ENV_MAGIC {
            return None;
        }
        let enc_id = body[L0_ENV_MAGIC.len()];
        let want = match enc {
            "zstd" => ENC_ZSTD,
            "gzip" => ENC_GZIP,
            _ => return None,
        };
        if enc_id != want {
            return None;
        }
        let seg_count = u32::from_be_bytes(
            body[L0_ENV_MAGIC.len() + 1..L0_ENV_MAGIC.len() + 5]
                .try_into()
                .ok()?,
        ) as usize;
        let mut cur = L0_ENV_MAGIC.len() + 5;
        let mut records: Vec<(bool, usize, usize)> = Vec::with_capacity(seg_count);
        for _ in 0..seg_count {
            if cur + 4 > body.len() {
                return None;
            }
            let hdr = u32::from_be_bytes(body[cur..cur + 4].try_into().ok()?);
            let raw = hdr & 0x8000_0000 != 0;
            let len = (hdr & 0x7FFF_FFFF) as usize;
            cur += 4;
            if cur + len > body.len() {
                return None;
            }
            records.push((raw, cur, len));
            if raw {
                cur += len;
            } else {
                // compressed records carry a trailing u32 decompressed length
                cur += len + 4;
            }
        }
        let nonce_member = compress_small(nonce.as_bytes(), enc_id)?;
        let mut out = Vec::with_capacity(body.len());
        for (i, (raw, off, len)) in records.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(&nonce_member);
            }
            if *raw {
                // A raw record between compressed ones is only possible in a
                // degenerate store; decode it as plain bytes (still valid to
                // emit — the caller asked for the assembled PLAIN body via
                // this function only when it needs compressed output, so a
                // raw record makes the envelope unusable for that purpose).
                return None;
            }
            out.extend_from_slice(&body[*off..*off + *len]);
        }
        Some(bytes::Bytes::from(out))
    }

    /// True when the body still carries the sentinel (i.e. it was stored with
    /// a substitutable nonce).
    #[cfg(test)]
    #[must_use]
    pub fn has_sentinel(&self) -> bool {
        match decode_envelope_segments(&self.entry.body) {
            Some(_) => seg_count_of(&self.entry.body) > 1,
            None => self
                .entry
                .body
                .windows(NONCE_SENTINEL.len())
                .any(|w| w == NONCE_SENTINEL.as_bytes()),
        }
    }
}

/// PERF-L0 (readiness): envelope magic. A stored body starting with these
/// bytes is `magic || enc_id || u32 BE seg_count || records...` where each
/// record is `u32 BE (len | 0x8000_0000 for raw) || bytes` (+ `u32 BE
/// orig_len` for compressed records). Segments are the body split on the
/// sentinel; the live nonce is spliced BETWEEN segments on serve.
pub const L0_ENV_MAGIC: &[u8; 5] = b"OXLC1";
const ENC_ZSTD: u8 = 1;
const ENC_GZIP: u8 = 2;

fn seg_count_of(stored: &[u8]) -> usize {
    if stored.len() < L0_ENV_MAGIC.len() + 5 || &stored[..L0_ENV_MAGIC.len()] != L0_ENV_MAGIC {
        return 0;
    }
    u32::from_be_bytes(
        stored[L0_ENV_MAGIC.len() + 1..L0_ENV_MAGIC.len() + 5]
            .try_into()
            .unwrap(),
    ) as usize
}

/// Decode an envelope into (`enc_id`, Vec<Vec<u8>> plain segments). `None` for
/// a plain (non-envelope) body.
fn decode_envelope_segments(stored: &[u8]) -> Option<Vec<Vec<u8>>> {
    if stored.len() < L0_ENV_MAGIC.len() + 5 || &stored[..L0_ENV_MAGIC.len()] != L0_ENV_MAGIC {
        return None;
    }
    let enc_id = stored[L0_ENV_MAGIC.len()];
    let seg_count = seg_count_of(stored);
    let mut cur = L0_ENV_MAGIC.len() + 5;
    let mut segs = Vec::with_capacity(seg_count);
    for _ in 0..seg_count {
        if cur + 4 > stored.len() {
            return None;
        }
        let hdr = u32::from_be_bytes(stored[cur..cur + 4].try_into().ok()?);
        let (raw, len) = (hdr & 0x8000_0000 != 0, (hdr & 0x7FFF_FFFF) as usize);
        cur += 4;
        if cur + len > stored.len() {
            return None;
        }
        let chunk = &stored[cur..cur + len];
        cur += len;
        if raw {
            segs.push(chunk.to_vec());
        } else {
            if cur + 4 > stored.len() {
                return None;
            }
            let orig_len = u32::from_be_bytes(stored[cur..cur + 4].try_into().ok()?) as usize;
            cur += 4;
            segs.push(decompress_segment(chunk, orig_len, enc_id)?);
        }
    }
    Some(segs)
}

/// Unified body materialization for hits AND single-flight followers: plain
/// sentineled bodies splice the nonce; envelope entries decode segments and
/// splice the nonce between them.
pub fn materialize_entry_body(entry: &Entry, nonce: &str) -> bytes::Bytes {
    if let Some(segs) = decode_envelope_segments(&entry.body) {
        let n = nonce.as_bytes();
        let mut out = Vec::with_capacity(entry.body.len() + segs.len() * n.len());
        for (i, seg) in segs.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(n);
            }
            out.extend_from_slice(seg);
        }
        return bytes::Bytes::from(out);
    }
    let body = &entry.body;
    if !body
        .windows(NONCE_SENTINEL.len())
        .any(|w| w == NONCE_SENTINEL.as_bytes())
    {
        return bytes::Bytes::copy_from_slice(body);
    }
    let pat = NONCE_SENTINEL.as_bytes();
    let mut out = Vec::with_capacity(body.len());
    let mut rest = &body[..];
    while let Some(i) = find_subslice(rest, pat) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(nonce.as_bytes());
        rest = &rest[i + pat.len()..];
    }
    out.extend_from_slice(rest);
    bytes::Bytes::from(out)
}

fn compress_segment(seg: &[u8], enc_id: u8) -> Option<Vec<u8>> {
    match enc_id {
        ENC_ZSTD => zstd::bulk::compress(seg, 3).ok(),
        ENC_GZIP => {
            use std::io::Write as _;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(3));
            e.write_all(seg).ok()?;
            e.finish().ok()
        }
        _ => None,
    }
}

fn decompress_segment(chunk: &[u8], orig_len: usize, enc_id: u8) -> Option<Vec<u8>> {
    match enc_id {
        ENC_ZSTD => zstd::bulk::decompress(chunk, orig_len).ok(),
        ENC_GZIP => {
            use std::io::Read as _;
            let mut out = Vec::with_capacity(orig_len);
            flate2::read::GzDecoder::new(chunk)
                .read_to_end(&mut out)
                .ok()?;
            Some(out)
        }
        _ => None,
    }
}

/// Compress ONLY the nonce (a few dozen bytes) into a single self-contained
/// frame/member so stored frames can be reused verbatim on a compressed hit.
fn compress_small(nonce: &[u8], enc_id: u8) -> Option<Vec<u8>> {
    compress_segment(nonce, enc_id)
}

/// PERF-L0 (readiness): encode a sentineled body as independent compressed
/// segments (one zstd frame / gzip member per segment). Concatenated frames
/// and members are VALID streams, so a hit reuses the stored frames and only
/// compresses the nonce. Returns `None` when the body has no sentinel (plain
/// bodies stay plain — they are request-independent and can be compressed
/// once by the pipeline).
pub fn encode_segments(body: &[u8]) -> Option<Vec<u8>> {
    let pat = NONCE_SENTINEL.as_bytes();
    if !body.windows(pat.len()).any(|w| w == pat) {
        return None;
    }
    // Prefer zstd; fall back to gzip (the two encodings the dynamic path
    // negotiates today).
    let enc_id = ENC_ZSTD;
    // Split on the multi-byte sentinel manually — slice::split matches
    // single elements only.
    let mut segments: Vec<&[u8]> = Vec::new();
    {
        let mut rest = body;
        while let Some(i) = find_subslice(rest, pat) {
            segments.push(&rest[..i]);
            rest = &rest[i + pat.len()..];
        }
        segments.push(rest);
    }
    let mut out = Vec::with_capacity(body.len() / 2 + 16);
    out.extend_from_slice(L0_ENV_MAGIC);
    out.push(enc_id);
    out.extend_from_slice(
        &u32::try_from(segments.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for seg in &segments {
        if let Some(c) = compress_segment(seg, enc_id) {
            out.extend_from_slice(&u32::try_from(c.len()).unwrap_or(u32::MAX).to_be_bytes());
            out.extend_from_slice(&c);
            out.extend_from_slice(&u32::try_from(seg.len()).unwrap_or(u32::MAX).to_be_bytes());
        } else {
            // Incompressible segment (should not happen for HTML): store raw.
            {
                out.extend_from_slice(
                    &(u32::try_from(seg.len()).unwrap_or(u32::MAX) | 0x8000_0000).to_be_bytes(),
                );
                out.extend_from_slice(seg);
            }
        }
    }
    Some(out)
}

/// P-03: first index of `needle` in `hay`, or `None`.
fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// A Vary fingerprint: the normalized dimensions a cached response depends on
/// (§11.2 / §14.1 `cache.l0.vary`).
///
/// `vary_headers` names the request headers the key is fingerprinted by
/// (case-insensitive). The fingerprint is a stable `name=value;name=value`
/// string in the configured order — a header absent from the request
/// contributes `name=` so a missing header is distinct from an empty one.
///
/// `accept-language` is always fingerprinted by its primary tag (`en-US,en;q=0.9`
/// → `en-us`), because that is what the i18n negotiation actually keys on.
/// Any other header is fingerprinted by its raw trimmed value.
pub fn vary_of(headers: &[(String, String)], vary_headers: &[String]) -> String {
    if vary_headers.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::with_capacity(vary_headers.len());
    for name in vary_headers {
        let lower = name.to_ascii_lowercase();
        let raw = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lower))
            .map_or("", |(_, v)| v.as_str());
        let value = if lower == "accept-language" {
            // Primary language tag: the first comma-separated entry, stripped
            // of its q-weight, lowercased.
            raw.split(',')
                .next()
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        } else {
            raw.trim().to_string()
        };
        parts.push(format!("{lower}={value}"));
    }
    // S-16: the values are attacker-controlled, so a unique header value per
    // request would mint unlimited cache keys (cache-fill DoS that evicts real
    // entries). Bound cardinality structurally: cap each component and, when
    // the whole fingerprint still carries too much entropy, collapse to a
    // single hash of the raw vary set.
    for p in &mut parts {
        if p.len() > 64 {
            p.truncate(64);
        }
    }
    let joined = parts.join(";");
    if joined.len() > 512 {
        let h = blake3::hash(joined.as_bytes());
        return format!("vary-hash={}", &h.to_hex()[..32]);
    }
    joined
}

/// True when a route's inferred/explicit mode is safe to cache at L0.
pub fn mode_is_cacheable(mode: Option<&str>) -> bool {
    matches!(mode, Some("static" | "isr"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxide_fw_cache::TieredCache;

    fn cache(ttl_secs: u64) -> L0Cache {
        let tier = Arc::new(TieredCache::new(16 * 1024 * 1024));
        L0Cache::new(tier, "build-abc", Duration::from_secs(ttl_secs))
    }

    #[tokio::test]
    async fn put_then_get_roundtrips() {
        let c = cache(60);
        c.put(L0Put {
            route: "routes/index",
            params: "{}",
            vary: "lang=",
            status: 200,
            headers: vec![("content-type".into(), "text/html".into())],
            body: b"<html>body</html>".to_vec(),
            tags: vec![],
        })
        .await;
        let got = c.get("routes/index", "{}", "lang=").await.expect("hit");
        assert_eq!(got.status(), 200);
        assert_eq!(got.entry.body, b"<html>body</html>");
        // V2-F55: the stored header rides verbatim, beside the generated
        // `Last-Modified` the IMS-only re-check compares against (the
        // generated value fills the gap — one header per name).
        assert_eq!(got.headers().len(), 2);
        assert!(
            got.headers()
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        );
        assert!(
            got.headers()
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
        );
    }

    #[tokio::test]
    async fn miss_on_unknown_key() {
        let c = cache(60);
        assert!(c.get("routes/x", "{}", "lang=").await.is_none());
    }

    #[tokio::test]
    async fn different_params_are_different_entries() {
        let c = cache(60);
        c.put(L0Put {
            route: "routes/blog/[slug]",
            params: "{\"slug\":\"a\"}",
            vary: "lang=",
            status: 200,
            headers: vec![],
            body: b"A".to_vec(),
            tags: vec![],
        })
        .await;
        c.put(L0Put {
            route: "routes/blog/[slug]",
            params: "{\"slug\":\"b\"}",
            vary: "lang=",
            status: 200,
            headers: vec![],
            body: b"B".to_vec(),
            tags: vec![],
        })
        .await;
        assert_eq!(
            c.get("routes/blog/[slug]", "{\"slug\":\"a\"}", "lang=")
                .await
                .unwrap()
                .entry
                .body,
            b"A"
        );
        assert_eq!(
            c.get("routes/blog/[slug]", "{\"slug\":\"b\"}", "lang=")
                .await
                .unwrap()
                .entry
                .body,
            b"B"
        );
    }

    #[tokio::test]
    async fn csp_header_is_never_stored() {
        let c = cache(60);
        c.put(L0Put {
            route: "r",
            params: "",
            vary: "",
            status: 200,
            headers: vec![
                ("content-type".into(), "text/html".into()),
                (
                    "content-security-policy".into(),
                    "script-src nonce-XYZ".into(),
                ),
            ],
            body: b"x".to_vec(),
            tags: vec![],
        })
        .await;
        let got = c.get("r", "", "").await.unwrap();
        assert!(
            !got.headers()
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-security-policy")),
            "the CSP header must be re-derived per request, never cached"
        );
    }

    #[tokio::test]
    async fn nonce_sentinel_is_substituted_on_materialize() {
        let c = cache(60);
        let body = format!("<script nonce=\"{NONCE_SENTINEL}\">x</script>");
        c.put(L0Put {
            route: "r",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: body.clone().into_bytes(),
            tags: vec![],
        })
        .await;
        let got = c.get("r", "", "").await.unwrap();
        assert!(got.has_sentinel());
        let served = String::from_utf8(got.materialize("REALNONCE").to_vec()).unwrap();
        assert!(served.contains("nonce=\"REALNONCE\""));
        assert!(!served.contains(NONCE_SENTINEL));
    }

    #[test]
    fn materialize_single_pass_matches_string_replace() {
        // P-03: the byte-level single-pass replace must be equivalent to the
        // old String::replace, including multiple sentinels and a nonce with
        // regex-special characters.
        let mk = |body: &[u8]| CachedResponse {
            entry: Arc::new(Entry {
                body: body.to_vec(),
                status: 200,
                headers: vec![],
                tags: vec![],
                policy: Policy {
                    ttl: Duration::from_secs(1),
                    swr: None,
                    stale_if_error: None,
                    soft_tags: true,
                },
                stored_at: 0,
                etag: String::new(),
            }),
            stale: false,
        };
        for nonce in ["abc", "$1\\x[", "n\u{00e9}"] {
            for body in [
                String::new(),
                "plain".to_string(),
                format!("a{NONCE_SENTINEL}b"),
                format!("{NONCE_SENTINEL}{NONCE_SENTINEL}"),
                format!("x{NONCE_SENTINEL}y{NONCE_SENTINEL}z"),
            ] {
                let got = mk(body.as_bytes()).materialize(nonce);
                let want = body.replace(NONCE_SENTINEL, nonce);
                assert_eq!(
                    got.as_ref(),
                    want.as_bytes(),
                    "nonce={nonce:?} body={body:?}"
                );
            }
        }
    }

    // ------------------------- PERF-L0 (readiness): segment-compressed entries

    #[test]
    fn envelope_roundtrips_through_materialize() {
        // put → make_entry encodes sentineled bodies; materialize decodes
        // them back to the nonce-spliced page.
        let c = cache(60);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let body = format!(
                "<html><head></head><body><script nonce=\"{NONCE_SENTINEL}\">x</script><p>mid</p><span data-n=\"{NONCE_SENTINEL}\"></span></body></html>"
            );
            c.put(L0Put {
                route: "r2",
                params: "",
                vary: "",
                status: 200,
                headers: vec![],
                body: body.clone().into_bytes(),
                tags: vec![],
            })
            .await;
            let got = c.get("r2", "", "").await.unwrap();
            assert!(got.has_sentinel());
            let plain = got.materialize("NN");
            assert_eq!(plain.as_ref(), body.replace(NONCE_SENTINEL, "NN").as_bytes());
        });
    }

    #[test]
    fn compressed_hit_reuses_frames_and_matches_plain() {
        // The compressed materialization must be a VALID zstd stream whose
        // decoded bytes equal the plain materialization — that is the whole
        // point (the hit path serves it with content-encoding: zstd).
        let c = cache(60);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let page = "A".repeat(2048);
            let body = format!(
                "<html><script nonce=\"{NONCE_SENTINEL}\"></script>{page}<i data-x=\"{NONCE_SENTINEL}\">z</i></html>"
            );
            c.put(L0Put {
                route: "r3",
                params: "",
                vary: "",
                status: 200,
                headers: vec![],
                body: body.clone().into_bytes(),
                tags: vec![],
            })
            .await;
            let got = c.get("r3", "", "").await.unwrap();
            let compressed = got
                .materialize_compressed("REALN", "zstd")
                .expect("envelope entry compresses");
            // Decode the assembled stream and compare to the plain body.
            let decoded = zstd::stream::decode_all(compressed.as_ref()).expect("valid zstd stream");
            let plain = got.materialize("REALN");
            assert_eq!(decoded, plain.as_ref());
            // A gzip-envelope entry does not satisfy a zstd request (None),
            // and a non-envelope entry never compresses.
            assert!(got.materialize_compressed("REALN", "gzip").is_none());
            let plain_entry = CachedResponse {
                entry: Arc::new({
                    let mut e = (*got.entry).clone();
                    e.body = b"<html>no nonce here</html>".to_vec();
                    e
                }),
                stale: false,
            };
            assert!(plain_entry.materialize_compressed("REALN", "zstd").is_none());
        });
    }

    #[test]
    fn plain_bodies_are_not_enveloped() {
        // A body without a sentinel stays plain (the pipeline compresses it
        // once; there is no per-request substitution to support).
        let c = cache(60);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            c.put(L0Put {
                route: "r4",
                params: "",
                vary: "",
                status: 200,
                headers: vec![],
                body: b"<html>static</html>".to_vec(),
                tags: vec![],
            })
            .await;
            let got = c.get("r4", "", "").await.unwrap();
            assert_eq!(got.entry.body, b"<html>static</html>");
            assert!(!got.entry.body.starts_with(L0_ENV_MAGIC));
        });
    }

    #[tokio::test]
    async fn stale_entry_is_a_miss() {
        // An entry past its TTL is not served. TTL 0 means `fresh_until ==
        // stored_at`, and `is_fresh` is `now <= stored_at` (the cache crate
        // pins this boundary), so a same-millisecond read is still fresh —
        // the test stores an entry that is unambiguously in the past.
        use oxide_fw_cache::{Entry, Policy};
        let tier = Arc::new(TieredCache::new(1 << 20));
        let c = L0Cache::new(tier.clone(), "build-x", Duration::from_secs(60));
        let key = {
            use oxide_fw_cache::{CacheKey, Layer};
            CacheKey {
                layer: Layer::L0,
                route: "r".into(),
                params: String::new(),
                vary: String::new(),
                build_id: "build-x".into(),
            }
            .canonical()
            .to_string()
        };
        let past = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
            - 10_000;
        tier.set(
            &key,
            Entry {
                body: b"x".to_vec(),
                status: 200,
                headers: vec![],
                tags: vec![],
                policy: Policy {
                    ttl: Duration::from_secs(1),
                    swr: None,
                    stale_if_error: None,
                    soft_tags: true,
                },
                stored_at: past,
                etag: String::new(),
            },
        )
        .await
        .unwrap();
        assert!(
            c.get("r", "", "").await.is_none(),
            "an entry whose TTL has elapsed is not served"
        );
    }

    #[tokio::test]
    async fn build_id_participates_in_the_key() {
        let tier: Arc<dyn CacheHandler> = Arc::new(TieredCache::new(1 << 20));
        let a = L0Cache::new(Arc::clone(&tier), "build-A", Duration::from_secs(60));
        let b = L0Cache::new(Arc::clone(&tier), "build-B", Duration::from_secs(60));
        a.put(L0Put {
            route: "r",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: b"A".to_vec(),
            tags: vec![],
        })
        .await;
        // A different build id must not see build-A's entry.
        assert!(b.get("r", "", "").await.is_none());
    }

    /// PERF-04: an entry past its TTL but within the SWR window is served as
    /// a *stale* hit; past the window it is a miss.
    #[tokio::test]
    async fn swr_window_serves_stale_then_expires() {
        use oxide_fw_cache::{CacheKey, Entry, Layer, Policy};
        let tier = Arc::new(TieredCache::new(1 << 20));
        let c = L0Cache::new(tier.clone(), "b", Duration::from_secs(1));
        let key = CacheKey {
            layer: Layer::L0,
            route: "r".into(),
            params: String::new(),
            vary: String::new(),
            build_id: "b".into(),
        }
        .canonical()
        .to_string();
        let now = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        // Stored 5 s ago, TTL 1 s, SWR 3600 s → stale but servable.
        tier.set(
            &key,
            Entry {
                body: b"BODY".to_vec(),
                status: 200,
                headers: vec![],
                tags: vec![],
                policy: Policy {
                    ttl: Duration::from_secs(1),
                    swr: Some(Duration::from_secs(3600)),
                    stale_if_error: None,
                    soft_tags: true,
                },
                stored_at: now.saturating_sub(5_000),
                etag: "abc".into(),
            },
        )
        .await
        .unwrap();
        let hit = c.get("r", "", "").await.expect("stale hit within SWR");
        assert!(hit.stale, "flagged stale");
        assert_eq!(hit.entry.body, b"BODY");
        assert_eq!(hit.etag(), "abc");

        // Stored 10 000 s ago → past TTL + SWR → miss.
        tier.set(
            &key,
            Entry {
                body: b"OLD".to_vec(),
                status: 200,
                headers: vec![],
                tags: vec![],
                policy: Policy {
                    ttl: Duration::from_secs(1),
                    swr: Some(Duration::from_secs(60)),
                    stale_if_error: None,
                    soft_tags: true,
                },
                stored_at: now.saturating_sub(10_000_000),
                etag: String::new(),
            },
        )
        .await
        .unwrap();
        assert!(c.get("r", "", "").await.is_none(), "expired");
    }

    /// PERF-04: a fresh put exposes a non-empty `ETag` for a 304.
    #[tokio::test]
    async fn fresh_hit_exposes_etag() {
        let c = cache(60);
        c.put(L0Put {
            route: "r",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: b"BODY".to_vec(),
            tags: vec![],
        })
        .await;
        let hit = c.get("r", "", "").await.unwrap();
        assert!(!hit.etag().is_empty(), "etag present");
        assert!(!hit.stale, "fresh");
    }

    #[test]
    fn vary_tracks_the_configured_headers() {
        let lang = vec!["accept-language".to_string()];
        // No header -> empty value, but the NAME is still present so a missing
        // header is distinct from an empty configured list.
        assert_eq!(vary_of(&[], &lang), "accept-language=");
        // The primary language tag is normalized (first entry, q-weight stripped,
        // lowercased) — what i18n negotiation actually keys on.
        assert_eq!(
            vary_of(
                &[("accept-language".into(), "en-US,en;q=0.9".into())],
                &lang
            ),
            "accept-language=en-us"
        );
        assert_eq!(
            vary_of(&[("Accept-Language".into(), "FR".into())], &lang),
            "accept-language=fr"
        );
        // An empty configured list disables header variance entirely.
        assert_eq!(vary_of(&[("accept-language".into(), "fr".into())], &[]), "");
    }

    #[test]
    fn vary_bounds_cardinality_for_attacker_values() {
        // S-16: a huge attacker-controlled header value must not become an
        // unbounded key component.
        let hdrs = vec!["x-junk".to_string()];
        let big = "a".repeat(10_000);
        let v = vary_of(&[("x-junk".into(), big)], &hdrs);
        assert!(v.len() <= 512, "vary fingerprint too long: {}", v.len());
        // Two distinct long values collapse to (possibly) the same hashed shape,
        // but the result must always be bounded.
        let v2 = vary_of(&[("x-junk".into(), "b".repeat(10_000))], &hdrs);
        assert!(v2.len() <= 512);
        // A short value is preserved verbatim.
        assert_eq!(
            vary_of(&[("x-junk".into(), "small".into())], &hdrs),
            "x-junk=small"
        );
    }

    #[test]
    fn vary_covers_arbitrary_configured_headers() {
        // A non-language header is fingerprinted by its raw trimmed value.
        let cfg = vec!["accept".to_string(), "x-tenant".to_string()];
        let got = vary_of(
            &[
                ("Accept".into(), "application/odf".into()),
                ("X-Tenant".into(), "acme".into()),
            ],
            &cfg,
        );
        assert_eq!(got, "accept=application/odf;x-tenant=acme");
        // A header absent from the request contributes an empty value.
        assert_eq!(
            vary_of(&[("accept".into(), "application/odf".into())], &cfg),
            "accept=application/odf;x-tenant="
        );
    }

    // ---------------------------------------------------------- BUG-01
    // The revalidate path: an entry tagged `path:<path>` must be
    // invalidated by `invalidate_path(<path>)`, and an entry tagged with the
    // route id must be invalidated by `invalidate_tag(<route>)`.

    #[tokio::test]
    async fn invalidate_path_removes_a_path_tagged_entry() {
        let c = cache(60);
        c.put(L0Put {
            route: "routes/index",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: b"HOME".to_vec(),
            tags: vec!["routes/index".into(), "path:/".into()],
        })
        .await;
        assert!(c.get("routes/index", "", "").await.is_some(), "cached");

        let n = c.invalidate_path("/", true).await;
        assert!(
            n >= 1,
            "invalidate_path must match the path:-tagged entry, got {n}"
        );
        assert!(
            c.get("routes/index", "", "").await.is_none(),
            "the entry is gone after invalidate_path"
        );
    }

    #[tokio::test]
    async fn invalidate_tag_removes_a_route_tagged_entry() {
        let c = cache(60);
        c.put(L0Put {
            route: "routes/index",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: b"HOME".to_vec(),
            tags: vec!["routes/index".into(), "path:/".into()],
        })
        .await;
        let n = c.invalidate_tag("routes/index", true).await;
        assert!(
            n >= 1,
            "invalidate_tag must match the route-tagged entry, got {n}"
        );
        assert!(c.get("routes/index", "", "").await.is_none());
    }

    #[tokio::test]
    async fn l0_and_a_second_consumer_share_one_handler() {
        // BUG-02: the L0 response cache and the worker's `'use cache'`
        // entries must live on the *same* handler, or invalidation on one
        // cannot reach the other. Two L0 caches over one TieredCache stand
        // in for "the L0 cache and the worker tier".
        let tier = Arc::new(TieredCache::new(1 << 20));
        let l0 = L0Cache::new(
            Arc::clone(&tier) as Arc<dyn CacheHandler>,
            "b",
            Duration::from_secs(60),
        );
        // A second writer on the same handler (the worker's cache_set).
        tier.set(
            "worker-entry",
            oxide_fw_cache::Entry {
                body: b"W".to_vec(),
                status: 200,
                headers: vec![],
                tags: vec!["path:/worker".into()],
                policy: oxide_fw_cache::Policy::default(),
                stored_at: u64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                )
                .unwrap_or(u64::MAX),
                etag: String::new(),
            },
        )
        .await
        .unwrap();
        // Invalidating through the L0 cache's handler reaches the worker's
        // entry: they are one tier.
        let n = l0.invalidate_path("/worker", true).await;
        assert!(n >= 1, "invalidation reaches the shared tier, got {n}");
        assert!(tier.get("worker-entry").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn invalidate_path_does_not_match_an_untagged_path() {
        // Before BUG-01 the put site tagged with the route id only; a path
        // event then matched nothing. This pins that an entry *without* the
        // path tag is not swept by an unrelated invalidate_path.
        let c = cache(60);
        c.put(L0Put {
            route: "routes/index",
            params: "",
            vary: "",
            status: 200,
            headers: vec![],
            body: b"H".to_vec(),
            tags: vec!["routes/index".into()],
        })
        .await;
        let _ = c.invalidate_path("/other", true).await;
        assert!(
            c.get("routes/index", "", "").await.is_some(),
            "unrelated path must not sweep"
        );
    }

    // ------------------------- V2-F55: the canonical conditional seam's store side

    /// The stored etag is the RFC-shaped weak form — the value the 304 and
    /// 200 responses serve as the `ETag` header — so a conforming client's
    /// echo matches the canonical comparison verbatim (the F55 wire).
    #[test]
    fn make_entry_stores_the_rfc_shaped_weak_etag() {
        let c = cache(60);
        let entry = c.make_entry(200, vec![], b"BODY".to_vec(), vec![]);
        assert!(
            entry.etag.starts_with("W/\"") && entry.etag.ends_with('"') && entry.etag.len() > 5,
            "the stored etag is the weak-quoted form: {:?}",
            entry.etag
        );
        // The quoted hash inside is the same digest the old bare form held.
        let quoted = &entry.etag[3..entry.etag.len() - 1];
        let mut h = blake3::Hasher::new();
        h.update(&entry.body);
        assert_eq!(
            quoted,
            &h.finalize().to_hex()[..16],
            "the digest is the body's"
        );
    }

    /// A store without a `Last-Modified` gains the generated one — the
    /// referent the IMS-only re-check compares against (the F55 upgrade).
    #[test]
    fn make_entry_generates_last_modified_when_absent() {
        let c = cache(60);
        let entry = c.make_entry(
            200,
            vec![("content-type".to_string(), "text/html".to_string())],
            b"BODY".to_vec(),
            vec![],
        );
        let lm = entry
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
            .count();
        assert_eq!(lm, 1, "exactly one generated Last-Modified");
        let (_, value) = entry
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
            .expect("present");
        let secs = oxide_fw_cache::parse_http_date(value).expect("the generated date parses");
        assert_eq!(secs, entry.stored_at / 1000, "the date is the store time");
    }

    /// A render that set its own `Last-Modified` keeps it verbatim — the
    /// generated value only fills the gap (the stored-header-wins rule).
    #[test]
    fn make_entry_stored_last_modified_wins() {
        let c = cache(60);
        let entry = c.make_entry(
            200,
            vec![(
                "Last-Modified".to_string(),
                "Sun, 06 Nov 1994 08:49:37 GMT".to_string(),
            )],
            b"BODY".to_vec(),
            vec![],
        );
        let lms: Vec<_> = entry
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
            .collect();
        assert_eq!(lms.len(), 1, "one header, the stored one");
        assert_eq!(lms[0].1, "Sun, 06 Nov 1994 08:49:37 GMT");
    }

    /// The `CachedResponse::serve_conditional` adapter answers the 304 with
    /// the canonical validator set and falls through to the stored
    /// representation when the validators do not match.
    #[tokio::test]
    async fn serve_conditional_composes_the_canonical_decision() {
        let c = cache(60);
        c.put(L0Put {
            route: "r",
            params: "",
            vary: "",
            status: 200,
            headers: vec![("content-type".to_string(), "text/html".to_string())],
            body: b"BODY".to_vec(),
            tags: vec![],
        })
        .await;
        let hit = c.get("r", "", "").await.expect("fresh");
        // The echoed validator: a 304 with the full validator set, no body.
        let out =
            hit.serve_conditional(&[("if-none-match".to_string(), hit.etag().to_string())], 0);
        let oxide_fw_cache::ServeOutcome::NotModified { headers } = out else {
            panic!("the echoed validator answers NotModified, got {out:?}")
        };
        for name in ["etag", "cache-control", "date", "last-modified"] {
            assert!(
                headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)),
                "the 304 set carries {name}: {headers:?}"
            );
        }
        // A non-matching validator: the Full outcome — the STORED
        // representation (sentinel included; the nonce pipeline
        // materializes its own body, the stage's full-hit path stays).
        let out =
            hit.serve_conditional(&[("if-none-match".to_string(), "\"nope\"".to_string())], 0);
        let oxide_fw_cache::ServeOutcome::Full {
            status,
            headers,
            body,
        } = out
        else {
            panic!("a mismatching validator serves in full, got {out:?}")
        };
        assert_eq!(status, 200);
        assert!(
            headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type")),
            "the stored headers ride the Full outcome"
        );
        assert_eq!(
            body.as_slice(),
            hit.entry.body.as_slice(),
            "the stored body verbatim"
        );
        // The IMS-only re-check against the generated Last-Modified.
        let (_, lm) = hit
            .entry
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
            .expect("generated at make_entry")
            .clone();
        let out = hit.serve_conditional(&[("if-modified-since".to_string(), lm)], 0);
        assert!(
            matches!(out, oxide_fw_cache::ServeOutcome::NotModified { .. }),
            "the IMS-only re-check answers NotModified"
        );
    }
}
