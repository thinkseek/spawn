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
