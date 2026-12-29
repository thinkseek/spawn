// Pure-TS zero-knowledge SRW1 decryptor (RFC 7748 X25519 + HKDF-SHA256 + chunked AES-256-GCM).
const P = (1n << 255n) - 19n;
const A24 = 121665n;
const BASEPOINT = new Uint8Array([9, ...new Array<number>(31).fill(0)]);
const HEADER_LEN = 52;
const MAGIC = [0x53, 0x52, 0x57, 0x31] as const;
const FLAG_GZIP = 0x01;
const KNOWN_FLAGS = FLAG_GZIP;
const MAX_DECOMPRESSED_BYTES = 16 * 1024 * 1024;
const ENC = new TextEncoder();

export interface ArchiveKey {
  readonly priv: Uint8Array;
  readonly pub: Uint8Array;
  readonly keyId: string;
}

const asBuf = (u: Uint8Array): Uint8Array<ArrayBuffer> => { const c = new Uint8Array(u.byteLength); c.set(u); return c; };
const modP = (x: bigint): bigint => ((x % P) + P) % P;
const powP = (base: bigint, exp: bigint): bigint => {
  let [r, b] = [1n, modP(base)];
  for (let e = exp; e > 0n; e >>= 1n) { if ((e & 1n) === 1n) r = (r * b) % P; b = (b * b) % P; }
  return r;
};
const toHex = (b: Uint8Array): string => Array.from(b, (v) => v.toString(16).padStart(2, "0")).join("");

/** RFC 7748 X25519 scalar multiplication (32-byte little-endian inputs). */
export function x25519(scalar: Uint8Array, uBytes: Uint8Array): Uint8Array {
  const k = new Uint8Array(scalar);
  k[0] = k[0]! & 248;
  k[31] = (k[31]! & 127) | 64;
  const u = new Uint8Array(uBytes);
  u[31] = u[31]! & 127;
  let x1 = 0n;
  for (let i = 31; i >= 0; i--) x1 = (x1 << 8n) | BigInt(u[i]!);
  x1 = modP(x1);
  let [x2, z2, x3, z3, swap] = [1n, 0n, x1, 1n, 0n];
  for (let t = 254; t >= 0; t--) {
    const kt = BigInt((k[t >> 3]! >> (t & 7)) & 1);
    if ((swap ^ kt) === 1n) [x2, x3, z2, z3] = [x3, x2, z3, z2];
    swap = kt;
    const [a, b] = [modP(x2 + z2), modP(x2 - z2)];
    const [aa, bb] = [(a * a) % P, (b * b) % P];
    const e = modP(aa - bb);
    const [da, cb] = [(modP(x3 - z3) * a) % P, (modP(x3 + z3) * b) % P];
    const [s, diff] = [modP(da + cb), modP(da - cb)];
    [x3, z3, x2, z2] = [(s * s) % P, (x1 * ((diff * diff) % P)) % P, (aa * bb) % P, (e * modP(aa + A24 * e)) % P];
  }
  if (swap === 1n) [x2, x3, z2, z3] = [x3, x2, z3, z2];
  let outVal = (x2 * powP(z2, P - 2n)) % P;
  const out = new Uint8Array(32);
  for (let i = 0; i < 32; i++, outVal >>= 8n) out[i] = Number(outVal & 0xffn);
  return out;
}

export async function sha256Hex(data: Uint8Array): Promise<string> {
  return toHex(new Uint8Array(await crypto.subtle.digest("SHA-256", asBuf(data))));
}

async function hmacSha256(key: Uint8Array, msg: Uint8Array): Promise<Uint8Array> {
  const k = await crypto.subtle.importKey("raw", asBuf(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return new Uint8Array(await crypto.subtle.sign("HMAC", k, asBuf(msg)));
}

/** Parses `srw1sec_...` or derives X25519 key via HKDF-SHA256 from existing Keep master-key seed. */
export async function parseArchiveKey(input: string): Promise<ArchiveKey> {
  const trimmed = input.trim();
  let priv: Uint8Array;
  if (trimmed.startsWith("srw1sec_")) {
    const raw = trimmed.slice(8);
    const bin = atob(raw.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (raw.length % 4)) % 4));
    priv = Uint8Array.from(bin, (ch) => ch.charCodeAt(0));
    if (priv.length !== 32) throw new Error("srw1sec_ 私钥长度无效（需 32 字节）");
  } else {
    const seed = ENC.encode(trimmed);
    if (seed.length < 16) throw new Error("密钥长度过短（至少 16 字节）");
    const prk = await hmacSha256(ENC.encode("spawn-raw-archive-derive-v1"), seed);
    priv = await hmacSha256(prk, new Uint8Array([...ENC.encode("x25519-recipient-v1"), 1]));
  }
  const pub = x25519(priv, BASEPOINT);
  return { priv, pub, keyId: (await sha256Hex(pub)).slice(0, 16) };
}

async function gunzipBounded(data: Uint8Array, maxBytes: number): Promise<Uint8Array> {
  const ds = new DecompressionStream("gzip");
  const writer = ds.writable.getWriter();
  const writePromise = writer.write(asBuf(data)).then(() => writer.close());
  writePromise.catch(() => {});
  const reader = ds.readable.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel("SRW1 decompressed payload exceeds limit");
        throw new Error("SRW1 解压后超出大小上限");
      }
      chunks.push(value);
    }
    await writePromise;
  } finally {
    reader.releaseLock();
  }
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) { out.set(c, off); off += c.length; }
  return out;
}

/** Decrypts one verified `SRW1` ciphertext blob locally via WebCrypto AES-256-GCM. */
export async function openSrw1(key: ArchiveKey, blob: Uint8Array): Promise<Uint8Array> {
  if (blob.length < HEADER_LEN) throw new Error("SRW1 分片长度不足");
  if (!MAGIC.every((m, i) => blob[i] === m)) throw new Error("不是有效的 SRW1 密文格式");
  const flags = blob[4]!;
  if ((flags & ~KNOWN_FLAGS) !== 0 || (blob[5]! | blob[6]! | blob[7]!) !== 0) {
    throw new Error("不支持的 SRW1 标志位");
  }
  const wantId = toHex(blob.subarray(8, 16));
  if (wantId !== key.keyId) throw new Error(`密钥指纹不匹配（需要 ${wantId}，当前 ${key.keyId}）`);
  const [ephPub, noncePrefix] = [blob.subarray(16, 48), blob.subarray(48, 52)];
  const shared = x25519(key.priv, ephPub);
  if (shared.every((b) => b === 0)) throw new Error("X25519 共享密钥无效");
  const salt = new Uint8Array(64);
  salt.set(ephPub, 0);
  salt.set(key.pub, 32);
  const baseKey = await crypto.subtle.importKey("raw", asBuf(shared), "HKDF", false, ["deriveKey"]);
  const cek = await crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: asBuf(salt), info: asBuf(ENC.encode("spawn-raw-session-v1")) },
    baseKey, { name: "AES-GCM", length: 256 }, false, ["decrypt"],
  );
  const chunks: Uint8Array[] = [];
  let [pos, total, idx] = [HEADER_LEN, 0, 0n];
  const view = new DataView(blob.buffer, blob.byteOffset, blob.byteLength);
  while (pos < blob.length) {
    if (pos + 4 > blob.length) throw new Error("SRW1 分块头截断");
    const ctLen = view.getUint32(pos, false);
    pos += 4;
    if (ctLen < 16 || pos + ctLen > blob.length) throw new Error("SRW1 分块体截断");
    const nonce = new Uint8Array(12);
    nonce.set(noncePrefix, 0);
    new DataView(nonce.buffer).setBigUint64(4, idx, false);
    const aad = new Uint8Array(HEADER_LEN + 9);
    aad.set(blob.subarray(0, HEADER_LEN), 0);
    new DataView(aad.buffer).setBigUint64(HEADER_LEN, idx, false);
    aad[HEADER_LEN + 8] = pos + ctLen === blob.length ? 1 : 0;
    const plain = new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: nonce, additionalData: aad }, cek, asBuf(blob.subarray(pos, pos + ctLen))));
    chunks.push(plain);
    total += plain.length;
    pos += ctLen;
    idx += 1n;
  }
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) { out.set(c, off); off += c.length; }
  return (flags & FLAG_GZIP) !== 0 ? await gunzipBounded(out, MAX_DECOMPRESSED_BYTES) : out;
}

/** Verifies each decrypted segment's SHA-256 and reassembles by byte offset. */
export async function reassembleDecrypted(
  parts: readonly { byteOffset: number; plain: Uint8Array; plainSha256: string }[],
): Promise<Uint8Array> {
  let end = 0;
  for (const p of parts) {
    if ((await sha256Hex(p.plain)) !== p.plainSha256) throw new Error(`明文校验失败（offset=${p.byteOffset}）`);
    end = Math.max(end, p.byteOffset + p.plain.length);
  }
  const out = new Uint8Array(end);
  for (const p of parts) out.set(p.plain, p.byteOffset);
  return out;
}
