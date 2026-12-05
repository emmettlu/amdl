use aes::{
    Aes128Dec,
    cipher::{Block, BlockCipherDecrypt, KeyInit},
};
use anyhow::{Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use sonic_rs::{JsonValueTrait, LazyValue};
use temari::{
    rounds::{CTX_SIZE, R1Entry, ST_SIZE, Template},
    template::ST_SLOTS,
};

pub const PREFETCH_URI: &str = "skd://itunes.apple.com/P000000000/s1/e1";

pub enum Key {
    Template(Box<Template>),
    Aes128Cbc(Box<(Aes128Dec, [u8; 16])>),
}

impl Key {
    pub fn parse(data: &LazyValue<'_>) -> Result<Self> {
        match data
            .get("arch")
            .as_ref()
            .and_then(JsonValueTrait::as_str)
            .unwrap_or("x86_64")
        {
            "aes128cbc" => Ok(Self::Aes128Cbc(Box::new((
                Aes128Dec::new(&block_field(data, "key")?.into()),
                block_field(data, "iv")?,
            )))),
            "x86_64" => {
                let ctx = decoded_field(data, "ctx")?;
                let state = decoded_field(data, "state")?;
                ensure!(ctx.len() == CTX_SIZE, "invalid FairPlay context length");
                ensure!(state.len() >= 0x2004, "invalid FairPlay state length");
                let mut st = [0; ST_SIZE];
                for slot in ST_SLOTS
                    .iter()
                    .map(|&slot| usize::from(slot))
                    .filter(|&slot| slot < ST_SIZE)
                {
                    let start = 0x2000 - slot;
                    st[slot] = u32::from_le_bytes(state[start..][..4].try_into()?);
                }
                let regs = R1Entry {
                    rdx: register(data, "rdx")?,
                    rcx: register(data, "rcx")?,
                    rax: register(data, "rax")?,
                    r9: register(data, "r9")?,
                    rbp: register(data, "rbp")?,
                };
                Ok(Self::Template(Box::new(Template::new(ctx, st, regs))))
            }
            arch => bail!("unsupported FairPlay template architecture {arch}"),
        }
    }

    pub fn decrypt(&self, sample: &mut [u8]) {
        match self {
            Self::Template(template) => {
                sample.copy_from_slice(&temari::rounds::decrypt(template, sample))
            }
            Self::Aes128Cbc(pair) => {
                let (cipher, iv) = pair.as_ref();
                let mut previous = *iv;
                let mut scratch = [[0; 16]; 32];
                for blocks in sample.as_chunks_mut::<16>().0.chunks_mut(scratch.len()) {
                    let ciphertext = &mut scratch[..blocks.len()];
                    ciphertext.copy_from_slice(blocks);
                    cipher.decrypt_blocks(Block::<Aes128Dec>::cast_slice_from_core_mut(blocks));
                    for (block, &encrypted) in blocks.iter_mut().zip(ciphertext.iter()) {
                        for (byte, chain) in block.iter_mut().zip(previous) {
                            *byte ^= chain;
                        }
                        previous = encrypted;
                    }
                }
            }
        }
    }
}

fn field<'a>(data: &'a LazyValue<'a>, name: &str) -> Result<LazyValue<'a>> {
    data.get(name)
        .filter(JsonValueTrait::is_str)
        .ok_or_else(|| anyhow!("missing FairPlay field {name}"))
}

fn decoded_field(data: &LazyValue<'_>, name: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(field(data, name)?.as_str().unwrap())
        .map_err(|_| anyhow!("invalid FairPlay field {name}"))
}

fn block_field(data: &LazyValue<'_>, name: &str) -> Result<[u8; 16]> {
    let mut block = [0; 16];
    let len = STANDARD
        .decode_slice(field(data, name)?.as_str().unwrap(), &mut block)
        .map_err(|_| anyhow!("invalid FairPlay {name}"))?;
    ensure!(len == block.len(), "invalid FairPlay {name} length");
    Ok(block)
}

fn register(data: &LazyValue<'_>, name: &str) -> Result<u32> {
    let Some(value) = data.get(name) else {
        return Ok(0);
    };
    let value = value.as_str().unwrap_or_else(|| value.as_raw_str()).trim();
    Ok(u64::from_str_radix(value.strip_prefix("0x").unwrap_or(value), 16)? as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_cbc_keeps_chaining_across_batches_and_leaves_the_tail() -> Result<()> {
        use aes::{Aes128, cipher::BlockCipherEncrypt};
        let aes = Aes128::new(&[7; 16].into());
        let json = sonic_rs::json!({"arch": "aes128cbc", "key": STANDARD.encode([7; 16]), "iv": STANDARD.encode([3; 16])});
        let raw = sonic_rs::to_string(&json)?;
        let key = Key::parse(&sonic_rs::from_str(&raw)?)?;
        let original: Vec<_> = (0..16 * 70 + 5).map(|index| index as u8).collect();
        let mut encrypted = original.clone();
        let mut iv = [3; 16];
        for block in encrypted.as_chunks_mut::<16>().0 {
            for (byte, chain) in block.iter_mut().zip(iv) {
                *byte ^= chain;
            }
            aes.encrypt_block(block.into());
            iv = *block;
        }
        key.decrypt(&mut encrypted);
        assert_eq!(encrypted, original);
        Ok(())
    }
}
