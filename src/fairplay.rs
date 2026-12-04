use aes::{
    Aes128,
    cipher::{Block, BlockCipherDecrypt, KeyInit},
};
use anyhow::{Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use sonic_rs::{JsonValueTrait, Value};
use temari::rounds::Template;

pub const PREFETCH_URI: &str = "skd://itunes.apple.com/P000000000/s1/e1";

pub enum Key {
    Template(Box<Template>),
    Aes128Cbc { cipher: Box<Aes128>, iv: [u8; 16] },
}

impl Key {
    pub fn parse(data: &Value) -> Result<Self> {
        match data
            .get("arch")
            .and_then(JsonValueTrait::as_str)
            .unwrap_or("x86_64")
        {
            "aes128cbc" => {
                let key = field(data, "key")?;
                let iv = field(data, "iv")?
                    .try_into()
                    .map_err(|_| anyhow!("invalid FairPlay IV length"))?;
                let cipher = Aes128::new_from_slice(&key)
                    .map_err(|_| anyhow!("invalid FairPlay AES key length"))?;
                Ok(Self::Aes128Cbc {
                    cipher: Box::new(cipher),
                    iv,
                })
            }
            "x86_64" => {
                ensure!(
                    field(data, "ctx")?.len() == 0x8000,
                    "invalid FairPlay context length"
                );
                ensure!(
                    field(data, "state")?.len() >= 0x2004,
                    "invalid FairPlay state length"
                );
                let encoded = sonic_rs::to_string(data)?;
                let template = temari::template::template_from_json(&encoded)
                    .map_err(|e| anyhow!("invalid FairPlay template: {e}"))?;
                Ok(Self::Template(Box::new(template)))
            }
            arch => bail!("unsupported FairPlay template architecture {arch}"),
        }
    }

    pub fn decrypt(&self, sample: &mut [u8]) {
        match self {
            Self::Template(template) => {
                sample.copy_from_slice(&temari::rounds::decrypt(template, sample))
            }
            Self::Aes128Cbc { cipher, iv } => {
                let mut previous = *iv;
                for chunk in sample.as_chunks_mut::<16>().0 {
                    let ciphertext = *chunk;
                    let mut block = Block::<Aes128>::from(ciphertext);
                    cipher.decrypt_block(&mut block);
                    for (byte, (plain, chain)) in
                        chunk.iter_mut().zip(block.into_iter().zip(previous))
                    {
                        *byte = plain ^ chain;
                    }
                    previous = ciphertext;
                }
            }
        }
    }
}

fn field(data: &Value, name: &str) -> Result<Vec<u8>> {
    let text = data
        .get(name)
        .and_then(JsonValueTrait::as_str)
        .ok_or_else(|| anyhow!("missing FairPlay field {name}"))?;
    STANDARD
        .decode(text)
        .map_err(|_| anyhow!("invalid FairPlay field {name}"))
}
