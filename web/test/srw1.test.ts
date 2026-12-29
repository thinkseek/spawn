import assert from "node:assert/strict";
import { test } from "node:test";
import { openSrw1, parseArchiveKey, reassembleDecrypted, sha256Hex, x25519 } from "../src/srw1.ts";

const fromHex = (hex: string): Uint8Array => Uint8Array.from({ length: hex.length / 2 }, (_, i) => Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16));
const toHex = (b: Uint8Array): string => Array.from(b, (v) => v.toString(16).padStart(2, "0")).join("");

test("RFC 7748 X25519 official test vectors match bit-for-bit", () => {
  assert.equal(
    toHex(x25519(fromHex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"), fromHex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c"))),
    "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
  );
  assert.equal(
    toHex(x25519(fromHex("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d"), fromHex("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493"))),
    "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
  );
});

test("SRW1 cross-language golden ciphertext decrypts verbatim and rejects tamper", async () => {
  const priv = fromHex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
  const key = await parseArchiveKey(`srw1sec_${Buffer.from(priv).toString("base64url")}`);
  assert.equal(key.keyId, "300c9c9603b92a4b");
  const ct = fromHex("5352573100000000300c9c9603b92a4bde9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f112233440000004b6b9abb2d38ebff072b6f8b53400c7f60ef557590ef2bf8683410a0972e95cea860a47b026f3fefcac8f1ba190bdb8a88277686ba80809a5efdb6809a861328e5aad081dc44df1a7ff905a5");
  assert.equal(new TextDecoder().decode(await openSrw1(key, ct)), '{"role":"user","content":"secret-token-sk-12345 verbatim"}\n');
  const tampered = new Uint8Array(ct);
  tampered[tampered.length - 1] ^= 0x01;
  await assert.rejects(() => openSrw1(key, tampered));
});

test("parseArchiveKey raw-seed HKDF matches Rust derive_from_seed bit-for-bit", async () => {
  assert.equal((await parseArchiveKey("existing-owner-backup-key-material-32bytes!\n")).keyId, "8c8f4e2166af8f3b");
  await assert.rejects(() => parseArchiveKey("too-short"));
});

test("reassembleDecrypted verifies SHA-256 and stitches offsets cleanly", async () => {
  const [a, b] = [new TextEncoder().encode("hello "), new TextEncoder().encode("world\n")];
  const merged = await reassembleDecrypted([
    { byteOffset: 0, plain: a, plainSha256: await sha256Hex(a) },
    { byteOffset: a.length, plain: b, plainSha256: await sha256Hex(b) },
  ]);
  assert.equal(new TextDecoder().decode(merged), "hello world\n");
  await assert.rejects(() => reassembleDecrypted([{ byteOffset: 0, plain: a, plainSha256: "0".repeat(64) }]));
});

test("SRW1_FLAG_GZIP cross-language golden ciphertext decrypts verbatim and rejects bad flags", async () => {
  const priv = fromHex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
  const key = await parseArchiveKey(`srw1sec_${Buffer.from(priv).toString("base64url")}`);
  const ct = fromHex("5352573101000000300c9c9603b92a4bde9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f11223344000000720f33c142548edd3d09e5536018e49c0bd98849aea66b4266207b1fd91c35fa96831f3f200fe36e2d298e80792ba4cb7ba398800b4ac6f8470c38f91e7d09a507bdcc3974a3299c4e62bbe3128f57df8798067f249fb9c40bd7c7599e9cf94615b613123f61c57e9675cf17784116a71f9a09");
  const want = '{"role":"assistant","content":"repeat-for-gzip-golden-vector-0123456789"}\n'.repeat(8);
  assert.equal(new TextDecoder().decode(await openSrw1(key, ct)), want);

  const flipped = new Uint8Array(ct);
  flipped[4] = 0;
  await assert.rejects(() => openSrw1(key, flipped));

  const unknown = new Uint8Array(ct);
  unknown[4] = 0x02;
  await assert.rejects(() => openSrw1(key, unknown));
});

test("SRW1_FLAG_GZIP rejects decompression bomb exceeding 16 MiB", async () => {
  const { gzipSync } = await import("node:zlib");
  const priv = fromHex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
  const ephPriv = fromHex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
  const key = await parseArchiveKey(`srw1sec_${Buffer.from(priv).toString("base64url")}`);
  const ephPub = x25519(ephPriv, new Uint8Array([9, ...new Array<number>(31).fill(0)]));
  const shared = x25519(ephPriv, key.pub);
  const noncePrefix = new Uint8Array([0x11, 0x22, 0x33, 0x44]);
  const header = new Uint8Array(52);
  header.set([0x53, 0x52, 0x57, 0x31, 0x01, 0, 0, 0], 0);
  header.set(fromHex(key.keyId), 8);
  header.set(ephPub, 16);
  header.set(noncePrefix, 48);
  const salt = new Uint8Array(64);
  salt.set(ephPub, 0);
  salt.set(key.pub, 32);
  const baseKey = await crypto.subtle.importKey("raw", shared, "HKDF", false, ["deriveKey"]);
  const cek = await crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt, info: new TextEncoder().encode("spawn-raw-session-v1") },
    baseKey, { name: "AES-GCM", length: 256 }, false, ["encrypt"],
  );
  const bombGz = gzipSync(new Uint8Array(16 * 1024 * 1024 + 1));
  const nonce = new Uint8Array(12);
  nonce.set(noncePrefix, 0);
  const aad = new Uint8Array(61);
  aad.set(header, 0);
  aad[60] = 1;
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce, additionalData: aad }, cek, bombGz));
  const container = new Uint8Array(52 + 4 + ct.length);
  container.set(header, 0);
  new DataView(container.buffer).setUint32(52, ct.length, false);
  container.set(ct, 56);
  await assert.rejects(() => openSrw1(key, container), /上限|limit/);
});
