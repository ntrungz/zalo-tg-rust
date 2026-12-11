use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::aead::consts::U16;
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::AesGcm;
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use md5::{Digest, Md5};
use percent_encoding::percent_decode_str;
use rand::Rng;
use serde_json::Value;
use std::io::Read;
use uuid::Uuid;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes192CbcEnc = cbc::Encryptor<Aes192>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

type Aes128CbcDec = cbc::Decryptor<Aes128>;
type Aes192CbcDec = cbc::Decryptor<Aes192>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

type Aes128Gcm16 = AesGcm<Aes128, U16>;
type Aes192Gcm16 = AesGcm<Aes192, U16>;
type Aes256Gcm16 = AesGcm<Aes256, U16>;

const ZCID_KEY: &str = "3FC4F0D2AB50057BCE0D90D9187A22B1";
const ZERO_IV: [u8; 16] = [0u8; 16];
const LARGE_FILE_CHUNK_SIZE: usize = 2_097_152; // 2MB

pub fn md5_hex(input: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(input);
    hex::encode(hasher.finalize())
}

pub fn get_sign_key(kind: &str, params: &[(&str, String)]) -> String {
    let mut sorted: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut s = String::with_capacity(7 + kind.len() + sorted.len() * 16);
    s.push_str("zsecure");
    s.push_str(kind);
    for (_, val) in sorted {
        s.push_str(val);
    }
    md5_hex(s.as_bytes())
}

pub struct ParamsEncryptor {
    pub zcid: String,
    pub zcid_ext: String,
    pub enc_ver: String,
    pub encrypt_key: String,
}

impl ParamsEncryptor {
    pub fn new(api_type: u32, imei: &str, first_launch_time: i64) -> Result<Self> {
        if api_type == 0 || imei.is_empty() || first_launch_time == 0 {
            bail!("createZcid: missing params");
        }
        let msg = format!("{api_type},{imei},{first_launch_time}");
        let zcid = Self::encode_aes_utf8_key(ZCID_KEY, &msg, true)?;
        let zcid_ext = Self::random_string(6, 12);
        Self::with_fixed(zcid, zcid_ext)
    }

    pub fn with_fixed(zcid: String, zcid_ext: String) -> Result<Self> {
        if zcid.is_empty() || zcid_ext.is_empty() {
            bail!("createEncryptKey: zcid or zcid_ext is empty");
        }
        let n = md5_hex(zcid_ext.as_bytes()).to_uppercase();
        let encrypt_key = Self::create_encrypt_key(&n, &zcid)?;
        Ok(Self {
            zcid,
            zcid_ext,
            enc_ver: "v2".to_string(),
            encrypt_key,
        })
    }

    pub fn random_string(min_len: usize, max_len: usize) -> String {
        let min_len = if min_len == 0 { 6 } else { min_len };
        let max_len = if max_len > min_len { max_len } else { 12 };
        let mut rng = rand::thread_rng();
        let len = rng.gen_range(min_len..=max_len);
        let mut out = String::with_capacity(len);
        while out.len() < len {
            let val: u64 = rng.gen();
            out.push_str(&format!("{val:016x}"));
        }
        out.truncate(len);
        out
    }

    fn process_str(s: &str) -> (Vec<char>, Vec<char>) {
        let mut even = Vec::new();
        let mut odd = Vec::new();
        for (i, ch) in s.chars().enumerate() {
            if i % 2 == 0 {
                even.push(ch);
            } else {
                odd.push(ch);
            }
        }
        (even, odd)
    }

    fn create_encrypt_key(n: &str, zcid: &str) -> Result<String> {
        let (even_n, _) = Self::process_str(n);
        let (even_a, mut odd_s) = Self::process_str(zcid);
        if even_n.len() < 8 || even_a.len() < 12 || odd_s.len() < 12 {
            bail!("createEncryptKey: insufficient character length");
        }
        odd_s.reverse();
        let mut key = String::with_capacity(32);
        for ch in even_n.iter().take(8) {
            key.push(*ch);
        }
        for ch in even_a.iter().take(12) {
            key.push(*ch);
        }
        for ch in odd_s.iter().take(12) {
            key.push(*ch);
        }
        Ok(key)
    }

    pub fn encode_aes_utf8_key(key: &str, msg: &str, hex_upper: bool) -> Result<String> {
        let ct = aes_cbc_encrypt(key.as_bytes(), msg.as_bytes())?;
        if hex_upper {
            Ok(hex::encode_upper(ct))
        } else {
            Ok(BASE64.encode(ct))
        }
    }

    pub fn get_params(&self) -> Vec<(&'static str, String)> {
        vec![
            ("zcid", self.zcid.clone()),
            ("zcid_ext", self.zcid_ext.clone()),
            ("enc_ver", self.enc_ver.clone()),
        ]
    }
}

fn aes_cbc_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let msg_len = plaintext.len();
    let padded_len = (msg_len / 16 + 1) * 16;
    let mut buf = vec![0u8; padded_len];
    buf[..msg_len].copy_from_slice(plaintext);
    let ct_len = match key.len() {
        16 => Aes128CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes128 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
            .map_err(|e| anyhow!("aes128 encrypt: {e}"))?
            .len(),
        24 => Aes192CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes192 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
            .map_err(|e| anyhow!("aes192 encrypt: {e}"))?
            .len(),
        32 => Aes256CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes256 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
            .map_err(|e| anyhow!("aes256 encrypt: {e}"))?
            .len(),
        other => bail!("Unsupported AES key length: {other} bytes"),
    };
    buf.truncate(ct_len);
    Ok(buf)
}

fn aes_cbc_decrypt(key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let mut buf = ciphertext.to_vec();
    let pt_len = match key.len() {
        16 => Aes128CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes128 init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes128 decrypt: {e}"))?
            .len(),
        24 => Aes192CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes192 init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes192 decrypt: {e}"))?
            .len(),
        32 => Aes256CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| anyhow!("aes256 init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes256 decrypt: {e}"))?
            .len(),
        other => bail!("Unsupported AES key length: {other} bytes"),
    };
    buf.truncate(pt_len);
    Ok(buf)
}

fn percent_decode_uri_component(s: &str) -> Result<String> {
    Ok(percent_decode_str(s).decode_utf8()?.into_owned())
}

pub fn encode_aes(secret_key_b64: &str, data: &str) -> Result<String> {
    let key = BASE64.decode(secret_key_b64.trim())?;
    let ct = aes_cbc_encrypt(&key, data.as_bytes())?;
    Ok(BASE64.encode(ct))
}

pub fn decode_aes(secret_key_b64: &str, data: &str) -> Result<String> {
    let unescaped = percent_decode_uri_component(data)?;
    let key = BASE64.decode(secret_key_b64.trim())?;
    let ct = BASE64.decode(unescaped.trim())?;
    let pt = aes_cbc_decrypt(&key, &ct)?;
    Ok(String::from_utf8(pt)?)
}

pub fn decrypt_resp(key_utf8: &str, data: &str) -> Result<Value> {
    let unescaped = percent_decode_uri_component(data)?;
    let ct = BASE64.decode(unescaped.trim())?;
    let pt = aes_cbc_decrypt(key_utf8.as_bytes(), &ct)?;
    let text = String::from_utf8(pt)?;
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => Ok(v),
        Err(_) => Ok(Value::String(text)),
    }
}

fn aes_gcm_decrypt_16_nonce(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    let nonce = GenericArray::from_slice(iv);
    let payload = Payload {
        msg: ciphertext,
        aad,
    };
    match key.len() {
        16 => Aes128Gcm16::new_from_slice(key)
            .map_err(|e| anyhow!("aes128-gcm init: {e}"))?
            .decrypt(nonce, payload)
            .map_err(|e| anyhow!("aes128-gcm decrypt: {e}")),
        24 => Aes192Gcm16::new_from_slice(key)
            .map_err(|e| anyhow!("aes192-gcm init: {e}"))?
            .decrypt(nonce, payload)
            .map_err(|e| anyhow!("aes192-gcm decrypt: {e}")),
        32 => Aes256Gcm16::new_from_slice(key)
            .map_err(|e| anyhow!("aes256-gcm init: {e}"))?
            .decrypt(nonce, payload)
            .map_err(|e| anyhow!("aes256-gcm decrypt: {e}")),
        other => bail!("Unsupported AES-GCM key length: {other} bytes"),
    }
}

fn inflate_bytes(data: &[u8]) -> Result<Vec<u8>> {
    // Try zlib first, then gzip, then raw deflate (matching pako.inflate behavior).
    let mut out = Vec::new();
    if ZlibDecoder::new(data).read_to_end(&mut out).is_ok() {
        return Ok(out);
    }
    out.clear();
    if GzDecoder::new(data).read_to_end(&mut out).is_ok() {
        return Ok(out);
    }
    out.clear();
    DeflateDecoder::new(data)
        .read_to_end(&mut out)
        .map_err(|e| anyhow!("inflate failed (zlib/gzip/raw deflate): {e}"))?;
    Ok(out)
}

pub fn decode_event_data(parsed: &Value, cipher_key_b64: Option<&str>) -> Result<Value> {
    let raw_data = parsed
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Invalid data, expected string"))?;
    let encrypt_type = parsed
        .get("encrypt")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("Invalid encrypt type, expected number"))?;
    if encrypt_type > 3 {
        bail!("Invalid encrypt type, expected 0-3 but got {encrypt_type}");
    }

    if encrypt_type == 0 {
        return Ok(serde_json::from_str(raw_data)?);
    }

    let decoded_bytes = if encrypt_type == 1 {
        BASE64.decode(raw_data.trim())?
    } else {
        let unescaped = percent_decode_uri_component(raw_data)?;
        BASE64.decode(unescaped.trim())?
    };

    let decrypted_bytes = if encrypt_type == 1 {
        decoded_bytes
    } else {
        let cipher_key = cipher_key_b64.ok_or_else(|| anyhow!("Missing cipher key"))?;
        if decoded_bytes.len() < 48 {
            bail!("Invalid data length ({} < 48)", decoded_bytes.len());
        }
        let key_bytes = BASE64.decode(cipher_key.trim())?;
        let iv = &decoded_bytes[0..16];
        let aad = &decoded_bytes[16..32];
        let ciphertext = &decoded_bytes[32..];
        aes_gcm_decrypt_16_nonce(&key_bytes, iv, aad, ciphertext)?
    };

    let decompressed = if encrypt_type == 3 {
        decrypted_bytes
    } else {
        inflate_bytes(&decrypted_bytes)?
    };

    let text = String::from_utf8(decompressed)?;
    Ok(serde_json::from_str(&text)?)
}

pub fn generate_zalo_uuid(user_agent: &str) -> String {
    format!("{}-{}", Uuid::new_v4(), md5_hex(user_agent.as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Md5LargeFileResult {
    pub current_chunk: usize,
    pub data: String,
}

/// Chunked 2MB MD5 matching `getMd5LargeFileObject` in zca-js `utils.js`.
pub fn md5_large_file(data: &[u8]) -> Md5LargeFileResult {
    let file_size = data.len();
    let chunks = (file_size + LARGE_FILE_CHUNK_SIZE - 1) / LARGE_FILE_CHUNK_SIZE;
    let mut hasher = Md5::new();
    let mut current_chunk = 0;

    if file_size == 0 {
        hasher.update([]);
        current_chunk = 1;
    } else {
        while current_chunk < chunks {
            let start = current_chunk * LARGE_FILE_CHUNK_SIZE;
            let end = (start + LARGE_FILE_CHUNK_SIZE).min(file_size);
            hasher.update(&data[start..end]);
            current_chunk += 1;
        }
    }

    Md5LargeFileResult {
        current_chunk,
        data: hex::encode(hasher.finalize()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS_JSON: &str = include_str!(
        "/home/opc/.gemini/antigravity/brain/04fcaaf9-d53f-48ed-a990-fa4dfd090c8e/scratch/ts-ref/vectors.json"
    );

    #[test]
    fn test_get_sign_key_sorting() {
        let params = vec![
            ("type", "30".to_string()),
            ("imei", "abc".to_string()),
            ("computer_name", "Web".to_string()),
            ("client_version", "671".to_string()),
        ];
        // Sorted keys: client_version, computer_name, imei, type
        let expected = md5_hex(b"zsecuregetserverinfo671Webabc30");
        assert_eq!(get_sign_key("getserverinfo", &params), expected);
        assert_eq!(expected.len(), 32);
    }

    #[test]
    fn test_vectors_params_encryptor() {
        let v: Value = serde_json::from_str(VECTORS_JSON).unwrap();
        let pe = &v["paramsEncryptor"];

        let enc_key = pe["encKey32"].as_str().unwrap();
        let plaintext = pe["plaintext"].as_str().unwrap();
        let hex_upper = pe["hexUpper"].as_str().unwrap();
        let base64 = pe["base64"].as_str().unwrap();

        assert_eq!(
            ParamsEncryptor::encode_aes_utf8_key(enc_key, plaintext, true).unwrap(),
            hex_upper
        );
        assert_eq!(
            ParamsEncryptor::encode_aes_utf8_key(enc_key, plaintext, false).unwrap(),
            base64
        );

        let zcid = pe["zcid"].as_str().unwrap().to_string();
        let zcid_ext = pe["zcid_ext"].as_str().unwrap().to_string();
        let encrypt_key = pe["encryptKey"].as_str().unwrap();
        let api_type = pe["type"].as_u64().unwrap() as u32;
        let imei = pe["imei"].as_str().unwrap();
        let flt = pe["firstLaunchTime"].as_i64().unwrap();

        let created_zcid = ParamsEncryptor::encode_aes_utf8_key(
            ZCID_KEY,
            &format!("{api_type},{imei},{flt}"),
            true,
        )
        .unwrap();
        assert_eq!(created_zcid, zcid);

        let fixed = ParamsEncryptor::with_fixed(zcid, zcid_ext).unwrap();
        assert_eq!(fixed.encrypt_key, encrypt_key);
    }

    #[test]
    fn test_vectors_aes_and_decrypt_resp() {
        let v: Value = serde_json::from_str(VECTORS_JSON).unwrap();
        let aes = &v["aes"];

        let k16 = aes["secretKey16"].as_str().unwrap();
        let p16 = aes["aes16Plain"].as_str().unwrap();
        let c16 = aes["aes16Cipher"].as_str().unwrap();
        assert_eq!(encode_aes(k16, p16).unwrap(), c16);
        assert_eq!(
            decode_aes(k16, c16).unwrap(),
            aes["aes16Decoded"].as_str().unwrap()
        );

        let k32 = aes["secretKey32"].as_str().unwrap();
        let p32 = aes["aes32Plain"].as_str().unwrap();
        let c32 = aes["aes32Cipher"].as_str().unwrap();
        assert_eq!(encode_aes(k32, p32).unwrap(), c32);
        assert_eq!(
            decode_aes(k32, c32).unwrap(),
            aes["aes32Decoded"].as_str().unwrap()
        );

        let enc_key = v["paramsEncryptor"]["encKey32"].as_str().unwrap();
        let resp_uri = aes["respCipherUri"].as_str().unwrap();
        let dec_resp = decrypt_resp(enc_key, resp_uri).unwrap();
        assert_eq!(dec_resp, aes["respDecrypted"]);
    }

    #[test]
    fn test_vectors_decode_event_data() {
        let v: Value = serde_json::from_str(VECTORS_JSON).unwrap();
        let ed = &v["eventData"];
        let ck = ed["cipherKeyB64"].as_str().unwrap();

        assert_eq!(decode_event_data(&ed["ev0"], None).unwrap(), ed["decoded0"]);
        assert_eq!(decode_event_data(&ed["ev1"], None).unwrap(), ed["decoded1"]);
        assert_eq!(
            decode_event_data(&ed["ev2"], Some(ck)).unwrap(),
            ed["decoded2"]
        );
        assert_eq!(
            decode_event_data(&ed["ev3"], Some(ck)).unwrap(),
            ed["decoded3"]
        );
    }

    #[test]
    fn test_generate_zalo_uuid_and_md5_large_file() {
        let ua = "Mozilla/5.0 Test";
        let uuid = generate_zalo_uuid(ua);
        let expected_suffix = md5_hex(ua.as_bytes());
        assert!(uuid.ends_with(&format!("-{expected_suffix}")));
        assert_eq!(uuid.len(), 36 + 1 + 32);

        let small = vec![b'a'; 100];
        let res_small = md5_large_file(&small);
        assert_eq!(res_small.current_chunk, 1);
        assert_eq!(res_small.data, md5_hex(&small));

        let multi = vec![0x42u8; LARGE_FILE_CHUNK_SIZE + 10];
        let res_multi = md5_large_file(&multi);
        assert_eq!(res_multi.current_chunk, 2);
        assert_eq!(res_multi.data, md5_hex(&multi));
    }
}
