//! Storage pathing (files.md §2). Rows store the *pieces* (folder, hash, prefix, suffix,
//! version, extension); the object key and CDN URL are derived with the pure functions here —
//! swapping the CDN host, bucket, or sharding scheme is a config/code change, zero rows touched.
//!
//! Key shape: `{folder}/{6 single-char shards}/{prefix}{hash}{suffix}{_vN}{ext}`, e.g.
//! `avatars/7/q/3/k/9/m/7q3k9m…4p6s_512.webp`. The 32-char lowercase Crockford `hash` is
//! **entropy** (160 bits — unguessable, collision-free), not a content hash; the key IS the
//! access token for public-CDN objects.

use std::fmt;

/// Crockford base32 alphabet, lowercase (no i, l, o, u).
const CROCKFORD: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Top-level bucket folders (`BucketFolder` — enums.md). A new folder is a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketFolder {
  Generations,
  Uploads,
  Samples,
  Avatars,
}

impl BucketFolder {
  pub fn as_str(&self) -> &'static str {
    match self {
      Self::Generations => "generations",
      Self::Uploads => "uploads",
      Self::Samples => "samples",
      Self::Avatars => "avatars",
    }
  }
}

impl fmt::Display for BucketFolder {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

/// Mint a fresh 32-char lowercase Crockford entropy hash for `bucket_hash` columns.
pub fn mint_bucket_hash() -> String {
  use rand::Rng;
  let mut rng = rand::thread_rng();
  (0..32).map(|_| CROCKFORD[rng.gen_range(0..CROCKFORD.len())] as char).collect()
}

/// The stored pieces that derive an object key (files.md §2). Named fields — never positional
/// string args — so call sites can't silently transpose prefix/suffix/extension.
#[derive(Debug, Clone)]
pub struct ObjectKeyParts<'a> {
  pub folder: BucketFolder,
  /// 32-char lowercase Crockford entropy ([`mint_bucket_hash`]).
  pub hash: &'a str,
  /// Optional filename prefix, e.g. `tokencraft_`.
  pub prefix: Option<&'a str>,
  /// Optional pre-extension suffix, e.g. `_512`.
  pub suffix: Option<&'a str>,
  /// Optional; renders as `_v{n}`; bump on re-process to bust caches.
  pub version: Option<u32>,
  /// Includes the leading period, e.g. `.png`.
  pub extension: Option<&'a str>,
}

/// Derive the object key from a row's stored pieces (files.md §2).
pub fn object_key(parts: ObjectKeyParts<'_>) -> String {
  let shards: Vec<String> = parts.hash.chars().take(6).map(String::from).collect();
  let filename = format!(
    "{}{}{}{}{}",
    parts.prefix.unwrap_or(""),
    parts.hash,
    parts.suffix.unwrap_or(""),
    parts.version.map(|v| format!("_v{v}")).unwrap_or_default(),
    parts.extension.unwrap_or(""),
  );
  format!("{}/{}/{}", parts.folder.as_str(), shards.join("/"), filename)
}

/// Derive the public CDN URL for an object key. The host comes from config, never a column.
pub fn cdn_url(cdn_base_url: &str, key: &str) -> String {
  format!("{}/{}", cdn_base_url.trim_end_matches('/'), key)
}

#[cfg(test)]
mod tests {
  use super::*;

  const HASH: &str = "7q3k9m2r5t8x1c4f7j0v2b5d8g1n4p6s";

  #[test]
  fn full_pieces_render_the_documented_key() {
    let key = object_key(ObjectKeyParts {
      folder: BucketFolder::Generations,
      hash: HASH,
      prefix: Some("tokencraft_"),
      suffix: Some("_seedance2p5"),
      version: Some(4),
      extension: Some(".mp4"),
    });
    assert_eq!(key, "generations/7/q/3/k/9/m/tokencraft_7q3k9m2r5t8x1c4f7j0v2b5d8g1n4p6s_seedance2p5_v4.mp4");
  }

  #[test]
  fn avatar_key_uses_suffix_and_no_version() {
    let key = object_key(ObjectKeyParts {
      folder: BucketFolder::Avatars,
      hash: HASH,
      prefix: None,
      suffix: Some("_512"),
      version: None,
      extension: Some(".webp"),
    });
    assert_eq!(key, "avatars/7/q/3/k/9/m/7q3k9m2r5t8x1c4f7j0v2b5d8g1n4p6s_512.webp");
  }

  #[test]
  fn bare_pieces_render_bare_key() {
    let key = object_key(ObjectKeyParts {
      folder: BucketFolder::Uploads,
      hash: HASH,
      prefix: None,
      suffix: None,
      version: None,
      extension: None,
    });
    assert_eq!(key, "uploads/7/q/3/k/9/m/7q3k9m2r5t8x1c4f7j0v2b5d8g1n4p6s");
  }

  #[test]
  fn minted_hashes_are_32_crockford_chars_and_unique() {
    let a = mint_bucket_hash();
    let b = mint_bucket_hash();
    assert_eq!(a.len(), 32);
    assert!(a.bytes().all(|c| CROCKFORD.contains(&c)));
    assert_ne!(a, b);
  }

  #[test]
  fn cdn_url_joins_without_double_slash() {
    assert_eq!(cdn_url("https://cdn.example.com/", "avatars/a/b.png"), "https://cdn.example.com/avatars/a/b.png");
    assert_eq!(cdn_url("https://cdn.example.com", "avatars/a/b.png"), "https://cdn.example.com/avatars/a/b.png");
  }
}
