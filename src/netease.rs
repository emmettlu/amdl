use crate::config::Config;
use aes::{
    Aes128, Aes128Enc,
    cipher::{
        Block, BlockCipherEncrypt, BlockModeEncrypt, KeyInit, KeyIvInit, block_padding::Pkcs7,
    },
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::stream;
use lofty::{config::ParseOptions, file::TaggedFileExt, probe::Probe, tag::Accessor};
use md5::{Digest, Md5};
use ntex::{
    client::{Client, ClientResponse},
    http::{
        body::{Body, SizedStream},
        header,
    },
    rt::spawn_blocking,
    time::{Millis, sleep, timeout},
    util::Bytes,
};
use num_bigint::BigUint;
use qrcode::{QrCode, render::unicode::Dense1x2};
use serde::{Deserialize, Serialize};
use sonic_rs::{JsonValueTrait, Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use url::Url;

const BUCKET: &str = "jd-musicrep-privatecloud-audio-public";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const CHUNK_SIZE: usize = 64 << 10;
const BITRATE: u32 = 999_000;

#[derive(Serialize, Deserialize)]
struct Session {
    device_id: String,
    cookies: BTreeMap<String, String>,
}

impl Session {
    fn path() -> Result<PathBuf> {
        Ok(Config::directory()
            .context("cannot find the NetEase session directory")?
            .join("netease.json"))
    }

    fn load() -> Result<Self> {
        let bytes = fs::read(Self::path()?).context("run amdl netease login to sign in")?;
        let session: Self = sonic_rs::from_slice(&bytes)?;
        ensure!(session.signed_in(), "run amdl netease login to sign in");
        Ok(session)
    }

    fn save(&self) -> Result<()> {
        let path = Self::path()?;
        let directory = path.parent().context("NetEase session directory missing")?;
        fs::create_dir_all(directory)?;
        let mut file = NamedTempFile::new_in(directory)?;
        file.write_all(&sonic_rs::to_vec(self)?)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    fn signed_in(&self) -> bool {
        self.cookies
            .get("MUSIC_U")
            .is_some_and(|token| !token.is_empty())
    }
}

struct Netease<'a> {
    client: &'a Client,
    desktop: &'a str,
    web: &'a str,
    lookup: &'a str,
}

impl<'a> Netease<'a> {
    fn new(client: &'a Client) -> Self {
        Self {
            client,
            desktop: "https://interfacepc.music.163.com",
            web: "https://music.163.com",
            lookup: "https://wanproxy.127.net/lbs",
        }
    }

    async fn request(&self, session: &mut Session, route: &str, mut data: Value) -> Result<Value> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let request_id = format!("{}_{:04}", now.as_millis(), now.subsec_micros() % 1000);
        let build = now.as_secs().to_string();
        let csrf = session.cookies.get("__csrf").map_or("", String::as_str);
        let mut headers = BTreeMap::from([
            ("os", "pc"),
            (
                "osver",
                "Microsoft-Windows-10-Professional-build-19045-64bit",
            ),
            ("appver", "3.1.29.205117"),
            ("channel", "netease"),
            ("versioncode", "140"),
            ("deviceId", session.device_id.as_str()),
            ("buildver", build.as_str()),
            ("requestId", request_id.as_str()),
            ("resolution", "1920x1080"),
            ("__csrf", csrf),
        ]);
        headers.extend(
            session
                .cookies
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        let cookie = headers
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        data["e_r"] = json!(false);
        let (url, form) = if route == "nos/token/alloc" {
            data["csrf_token"] = json!(csrf);
            let (params, key) = weapi(&sonic_rs::to_vec(&data)?)?;
            (
                format!("{}/weapi/{route}", self.web),
                vec![("params", params), ("encSecKey", key)],
            )
        } else {
            data["header"] = sonic_rs::to_value(&headers)?;
            (
                format!("{}/eapi/{route}", self.desktop),
                vec![("params", eapi(route, &sonic_rs::to_string(&data)?))],
            )
        };
        let response = self.client.post(url.as_str())
            .header(header::COOKIE, cookie)
            .header(header::REFERER, self.web)
            .header(header::USER_AGENT, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36 NeteaseMusicDesktop/3.1.29.205117")
            .timeout(REQUEST_TIMEOUT)
            .send_form(&form)
            .await
            .map_err(|error| anyhow!("{error}"))
            .with_context(|| format!("NetEase {route}"))?;
        ensure!(
            response.status().is_success(),
            "NetEase {route} returned HTTP {}",
            response.status()
        );
        for value in response.headers().get_all(header::SET_COOKIE) {
            if let Some((name @ ("MUSIC_U" | "__csrf" | "NMTID"), value)) = value
                .to_str()
                .ok()
                .and_then(|value| value.split(';').next()?.split_once('='))
            {
                session.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        response_json(response)
            .await
            .with_context(|| format!("read NetEase {route} response"))
    }

    async fn call(&self, session: &mut Session, route: &str, data: Value) -> Result<Value> {
        let response = self.request(session, route, data).await?;
        let code = number(response.get("code"));
        ensure!(
            code == Some(200),
            "NetEase {route} returned code {}",
            code.context("NetEase response has no code")?
        );
        Ok(response)
    }

    async fn upload(
        &self,
        session: &mut Session,
        track: Track,
        retry_delay_secs: u32,
        mut retries_left: u32,
    ) -> Result<()> {
        let delay = Millis::from_secs(retry_delay_secs);
        loop {
            match self.upload_once(session, &track).await? {
                200 => return Ok(()),
                400 if retries_left > 0 => retries_left -= 1,
                code => bail!("NetEase cloud/pub/v2 returned code {code}"),
            }
            if !delay.is_zero() {
                sleep(delay).await;
            }
        }
    }

    async fn upload_once(&self, session: &mut Session, track: &Track) -> Result<i64> {
        let check = self.call(session, "cloud/upload/check", json!({
            "bitrate": BITRATE.to_string(), "ext": "", "length": track.size, "md5": track.md5,
            "songId": "0", "version": 1
        })).await?;
        let needs_upload = check
            .get("needUpload")
            .and_then(JsonValueTrait::as_bool)
            .context("cloud upload flag missing")?;
        if !needs_upload {
            let songs = sonic_rs::to_string(&json!([{
                "md5": track.md5, "songId": -2, "bitrate": BITRATE, "fileSize": track.size
            }]))?;
            let response = self
                .call(
                    session,
                    "cloud/upload/check/v2",
                    json!({"uploadType": 0, "songs": songs}),
                )
                .await?;
            let matched = response
                .get("data")
                .and_then(|data| data.get(0))
                .context("cloud upload match missing")?;
            ensure!(
                matches!(number(matched.get("upload")), Some(0 | 1)),
                "matched track cannot be imported into NetEase Cloud Music"
            );
            let song_id = field(matched, "songId")?;
            let songs = sonic_rs::to_string(&json!([{
                "songId": song_id, "bitrate": BITRATE, "song": track.title, "artist": track.artist,
                "album": track.album, "fileName": format!("{}.{}", track.title, track.ext)
            }]))?;
            let imported = self
                .call(
                    session,
                    "cloud/user/song/import",
                    json!({"uploadType": 0, "songs": songs}),
                )
                .await?;
            ensure!(
                imported["data"]["successIds"]
                    .get(0)
                    .is_some_and(|id| !id.is_null()),
                "NetEase cloud/user/song/import did not confirm the track"
            );
            return Ok(200);
        }

        let song_id = field(&check, "songId")?;
        let filename = track
            .name
            .rsplit_once('.')
            .map_or(&*track.name, |(stem, _)| stem);
        let filename = filename
            .split_whitespace()
            .collect::<String>()
            .replace('.', "_");
        let allocation = self
            .call(
                session,
                "nos/token/alloc",
                json!({
                    "bucket": BUCKET, "ext": track.ext, "filename": filename, "local": false,
                    "nos_product": 3, "type": "audio", "md5": track.md5
                }),
            )
            .await?;
        let allocation = field(&allocation, "result")?;
        let object = field(allocation, "objectKey")?
            .as_str()
            .context("invalid NOS object key")?;
        let token = field(allocation, "token")?
            .as_str()
            .context("invalid NOS upload token")?;
        let resource_id = field(allocation, "resourceId")?;
        self.upload_bytes(
            &track.md5,
            &track.ext,
            object,
            token,
            track.file.try_clone()?,
            track.size,
        )
        .await?;
        let uploaded = self
            .call(
                session,
                "upload/cloud/info/v2",
                json!({
                    "md5": track.md5, "songid": song_id, "filename": track.name,
                    "song": track.title, "artist": track.artist, "album": track.album,
                    "bitrate": BITRATE.to_string(), "resourceId": resource_id
                }),
            )
            .await?;
        let published = self
            .request(
                session,
                "cloud/pub/v2",
                json!({"songid": field(&uploaded, "songId")?}),
            )
            .await?;
        number(published.get("code")).context("NetEase cloud/pub/v2 response has no code")
    }

    async fn upload_bytes(
        &self,
        md5: &str,
        ext: &str,
        object: &str,
        token: &str,
        mut file: File,
        size: u64,
    ) -> Result<()> {
        let lookup = self
            .client
            .get(self.lookup)
            .query(&[("version", "1.0"), ("bucketname", BUCKET)])
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow!("{error}"))
            .context("find the NOS upload server")?;
        ensure!(
            lookup.status().is_success(),
            "NOS lookup returned HTTP {}",
            lookup.status()
        );
        let servers = response_json(lookup)
            .await
            .context("read NOS upload server list")?;
        let host = servers
            .get("upload")
            .and_then(|hosts| hosts.get(0))
            .and_then(JsonValueTrait::as_str)
            .context("NOS upload server missing")?;
        let mut url = Url::parse(host)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none(),
            "invalid NOS upload server"
        );
        url.path_segments_mut()
            .map_err(|_| anyhow!("invalid NOS upload URL"))?
            .pop_if_empty()
            .extend([BUCKET, object]);
        url.query_pairs_mut().extend_pairs([
            ("offset", "0"),
            ("complete", "true"),
            ("version", "1.0"),
        ]);
        let file = spawn_blocking(move || {
            file.rewind()?;
            Ok::<_, io::Error>(file)
        })
        .await??;
        let stream = stream::try_unfold(file.take(size), |mut file| async move {
            if file.limit() == 0 {
                return Ok(None);
            }
            let (file, bytes) = spawn_blocking(move || {
                let mut bytes = vec![0; CHUNK_SIZE];
                let read = file.read(&mut bytes)?;
                ensure!(read > 0, "audio file shortened during upload");
                bytes.truncate(read);
                Ok::<_, anyhow::Error>((file, Bytes::from(bytes)))
            })
            .await
            .map_err(|error| Rc::new(error) as Rc<dyn Error>)?
            .map_err(|error| Rc::from(error.into_boxed_dyn_error() as Box<dyn Error>))?;
            Ok(Some((bytes, file)))
        });
        let mime = if ext == "flac" {
            "audio/flac"
        } else {
            "audio/mp4"
        };
        let response = self
            .client
            .post(url.as_str())
            .timeout(UPLOAD_TIMEOUT)
            .header("x-nos-token", token)
            .header("content-md5", md5)
            .header(header::CONTENT_TYPE, mime)
            .send_body(Body::from_message(SizedStream::new(size, Box::pin(stream))))
            .await
            .map_err(|error| anyhow!("{error}"))
            .context("transfer audio to NOS")?;
        ensure!(
            response.status().is_success(),
            "NOS upload returned HTTP {}",
            response.status()
        );
        Ok(())
    }
}

pub async fn login(client: &Client) -> Result<()> {
    let mut device_id = [0; 26];
    getrandom::fill(&mut device_id).map_err(|error| anyhow!("{error}"))?;
    let mut session = Session {
        device_id: hex::encode_upper(device_id),
        cookies: BTreeMap::new(),
    };
    let api = Netease::new(client);
    let response = api
        .call(&mut session, "login/qrcode/unikey", json!({"type": 3}))
        .await?;
    let key = field(&response, "unikey")?
        .as_str()
        .context("invalid NetEase QR key")?;
    let mut url = Url::parse("https://music.163.com/login")?;
    url.query_pairs_mut().append_pair("codekey", key);
    let qr = QrCode::new(url.as_str())
        .map_err(|error| anyhow!("{error}"))?
        .render::<Dense1x2>()
        .build();
    println!("Scan with NetEase Cloud Music\n\x1b[30;47m{qr}\x1b[0m");
    io::stdout().flush()?;
    timeout(Duration::from_secs(180), async {
        loop {
            let response = api
                .request(
                    &mut session,
                    "login/qrcode/client/login",
                    json!({"key": key, "type": 3}),
                )
                .await?;
            match number(response.get("code")) {
                Some(803) => return Ok(()),
                Some(800) => bail!("NetEase QR code expired"),
                Some(801 | 802) => sleep(Duration::from_secs(2)).await,
                code => bail!("NetEase QR login returned code {code:?}"),
            }
        }
    })
    .await
    .map_err(|()| anyhow!("NetEase QR login timed out"))??;
    ensure!(
        session.signed_in(),
        "NetEase login did not return a session"
    );
    spawn_blocking(move || session.save()).await??;
    println!("Signed in to NetEase Cloud Music");
    Ok(())
}

pub async fn upload(client: &Client, path: &Path) -> Result<()> {
    let config = Config::default();
    upload_with_retry(
        client,
        path,
        config.netease_retry_delay_secs,
        config.netease_max_retries,
    )
    .await
}

pub(crate) async fn upload_with_retry(
    client: &Client,
    path: &Path,
    retry_delay_secs: u32,
    max_retries: u32,
) -> Result<()> {
    let path = path.to_owned();
    let (mut session, track) =
        spawn_blocking(move || Ok::<_, anyhow::Error>((Session::load()?, Track::open(&path)?)))
            .await??;
    Netease::new(client)
        .upload(&mut session, track, retry_delay_secs, max_retries)
        .await
}

struct Track {
    file: File,
    size: u64,
    md5: String,
    name: String,
    ext: String,
    title: String,
    artist: String,
    album: String,
}

impl Track {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut hash = Md5::new();
        let mut chunk = vec![0; CHUNK_SIZE];
        let mut size = 0;
        loop {
            let read = file.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            size += read as u64;
            hash.update(&chunk[..read]);
        }
        ensure!(size > 0, "audio file is empty");
        let tags = Probe::open(path).ok().and_then(|probe| {
            probe
                .options(
                    ParseOptions::new()
                        .read_properties(false)
                        .read_cover_art(false),
                )
                .read()
                .ok()
        });
        let tag = tags
            .as_ref()
            .and_then(|file| file.primary_tag().or_else(|| file.first_tag()));
        Ok(Self {
            file,
            size,
            md5: hex::encode(hash.finalize()),
            name: path
                .file_name()
                .context("audio filename missing")?
                .to_string_lossy()
                .into_owned(),
            ext: path
                .extension()
                .context("audio extension missing")?
                .to_string_lossy()
                .to_ascii_lowercase(),
            title: tag
                .and_then(Accessor::title)
                .filter(|value| !value.is_empty())
                .map_or_else(
                    || {
                        path.file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    },
                    |value| value.into_owned(),
                ),
            artist: tag
                .and_then(Accessor::artist)
                .filter(|value| !value.is_empty())
                .map_or_else(|| "未知艺术家".to_owned(), |value| value.into_owned()),
            album: tag
                .and_then(Accessor::album)
                .filter(|value| !value.is_empty())
                .map_or_else(|| "未知专辑".to_owned(), |value| value.into_owned()),
        })
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a Value> {
    value
        .get(name)
        .filter(|value| !value.is_null())
        .with_context(|| format!("NetEase response missing {name}"))
}

fn number(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

async fn response_json(response: ClientResponse) -> Result<Value> {
    let body = response.body().limit(1 << 20).await?;
    sonic_rs::from_slice(&body).map_err(|_| anyhow!("invalid JSON response"))
}

fn eapi(route: &str, json: &str) -> String {
    let path = format!("/api/{route}");
    let digest = hex::encode(Md5::digest(format!("nobody{path}use{json}md5forencrypt")));
    let mut data = format!("{path}-36cd479b6b5-{json}-36cd479b6b5-{digest}").into_bytes();
    let padding = 16 - data.len() % 16;
    data.resize(data.len() + padding, padding as u8);
    let cipher = Aes128Enc::new(b"e82ckenh8dichen8".into());
    cipher.encrypt_blocks(Block::<Aes128Enc>::cast_slice_from_core_mut(
        data.as_chunks_mut::<16>().0,
    ));
    hex::encode_upper(data)
}

fn weapi(json: &[u8]) -> Result<(String, String)> {
    const MODULUS: &[u8] = b"E0B509F6259DF8642DBC35662901477DF22677EC152B5FF68ACE615BB7B725152B3AB17A876AEA8A5AA76D2E417629EC4EE341F56135FCCF695280104E0312ECBDA92557C93870114AF6C9D05C4F7F0C3685B7A46BEE255932575CCE10B424D813CFE4875D3E82047B97DDEF52741D546B8E289DC6935B3ECE0462DB0A22B8E7";
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut secret = [0; 16];
    getrandom::fill(&mut secret).map_err(|error| anyhow!("{error}"))?;
    secret
        .iter_mut()
        .for_each(|byte| *byte = ALPHABET[usize::from(*byte) % ALPHABET.len()]);
    let encrypt = |input: &[u8], key: &[u8; 16]| {
        let mut buffer = input.to_vec();
        buffer.resize(input.len() + 16, 0);
        let bytes = cbc::Encryptor::<Aes128>::new(key.into(), b"0102030405060708".into())
            .encrypt_padded::<Pkcs7>(&mut buffer, input.len())
            .expect("room for AES padding");
        STANDARD.encode(bytes)
    };
    let params = encrypt(encrypt(json, b"0CoJUm6Qyw8W8jud").as_bytes(), &secret);
    let modulus = BigUint::parse_bytes(MODULUS, 16).expect("valid NetEase public modulus");
    let key = BigUint::from_bytes_le(&secret).modpow(&BigUint::from(65_537u32), &modulus);
    Ok((params, format!("{key:0256x}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::{Aes128Dec, cipher::BlockCipherDecrypt};
    use ntex::web::{self, App, HttpRequest, HttpResponse, test};
    use std::sync::{Arc, Mutex};

    fn decode_request(body: &[u8]) -> Value {
        let params = url::form_urlencoded::parse(body)
            .find_map(|(key, value)| (key == "params").then_some(value))
            .unwrap();
        let mut bytes = hex::decode(params.as_bytes()).unwrap();
        Aes128Dec::new(b"e82ckenh8dichen8".into()).decrypt_blocks(
            Block::<Aes128Dec>::cast_slice_from_core_mut(bytes.as_chunks_mut::<16>().0),
        );
        bytes.truncate(bytes.len() - usize::from(*bytes.last().unwrap()));
        let text = std::str::from_utf8(&bytes).unwrap();
        let mut parts = text.splitn(3, "-36cd479b6b5-");
        let path = parts.next().unwrap();
        let json = parts.next().unwrap();
        let digest = parts.next().unwrap();
        assert_eq!(
            digest,
            hex::encode(Md5::digest(format!("nobody{path}use{json}md5forencrypt")))
        );
        sonic_rs::from_str(json).unwrap()
    }

    #[ntex::test]
    async fn uploads_nos_bytes_or_imports_an_exact_match() -> Result<()> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        let server = test::server(async move |_| {
            let requests = requests.clone();
            App::new().service(web::resource("/{path}*").to(async move |request: HttpRequest, body: Bytes| {
                let path = request.path();
                requests.lock().unwrap().push(path.to_owned());
                if path == "/lbs" {
                    assert!(request.query_string().contains(BUCKET));
                    return HttpResponse::Ok().json(&json!({"upload": [format!("http://{}", request.headers().get(header::HOST).unwrap().to_str().unwrap())]}));
                }
                if path.starts_with(&format!("/{BUCKET}/")) {
                    assert_eq!(path, format!("/{BUCKET}/folder%2Fobject"));
                    assert_eq!(request.query_string(), "offset=0&complete=true&version=1.0");
                    assert_eq!(request.headers().get("x-nos-token").unwrap(), "test-token");
                    assert_eq!(request.headers().get(header::CONTENT_LENGTH).unwrap(), "5");
                    assert!(request.headers().get(header::COOKIE).is_none());
                    assert_eq!(&body[..], b"audio");
                    return HttpResponse::Ok().build();
                }
                assert!(request.headers().get(header::COOKIE).unwrap().to_str().unwrap().contains("MUSIC_U=test-session"));
                if path == "/weapi/nos/token/alloc" {
                    let form: BTreeMap<_, _> = url::form_urlencoded::parse(&body).collect();
                    assert_eq!(form.get("encSecKey").unwrap().len(), 256);
                    assert!(!form.get("params").unwrap().is_empty());
                    return HttpResponse::Ok().json(&json!({"code": 200, "result": {
                        "objectKey": "folder/object", "token": "test-token", "resourceId": 7
                    }}));
                }
                let data = decode_request(&body);
                assert_eq!(data["header"]["MUSIC_U"].as_str(), Some("test-session"));
                let response = match path {
                    "/eapi/cloud/upload/check" => json!({
                        "code": "200", "songId": 42, "needUpload": data["md5"].as_str() == Some(&hex::encode(Md5::digest(b"audio")))
                    }),
                    "/eapi/upload/cloud/info/v2" => {
                        assert_eq!(data["resourceId"].as_i64(), Some(7));
                        assert_eq!(data["filename"].as_str(), Some("曲目.flac"));
                        json!({"code": 200, "songId": 15})
                    }
                    "/eapi/cloud/pub/v2" => {
                        assert_eq!(data["songid"].as_i64(), Some(15));
                        let attempts = requests.lock().unwrap().iter().filter(|seen| *seen == path).count();
                        json!({"code": if attempts == 4 { 200 } else { 400 }})
                    }
                    "/eapi/cloud/upload/check/v2" => {
                        let songs: Value = sonic_rs::from_str(data["songs"].as_str().unwrap()).unwrap();
                        let uploaded = songs[0]["md5"].as_str() == Some(&hex::encode(Md5::digest(b"uploaded")));
                        json!({"code": 200, "data": [{"songId": 16, "upload": u8::from(uploaded)}]})
                    }
                    "/eapi/cloud/user/song/import" => {
                        let songs: Value = sonic_rs::from_str(data["songs"].as_str().unwrap()).unwrap();
                        assert_eq!(songs[0]["songId"].as_i64(), Some(16));
                        let attempts = requests.lock().unwrap().iter().filter(|seen| *seen == path).count();
                        if attempts <= 2 {
                            json!({"code": 200, "data": {"successIds": [16], "failed": []}})
                        } else {
                            json!({"code": 200, "data": {"successIds": [], "failed": [{"songId": 16}]}})
                        }
                    }
                    _ => return HttpResponse::NotFound().build(),
                };
                HttpResponse::Ok().json(&response)
            }))
        });
        let base = server.url("");
        let base = base.trim_end_matches('/');
        let lookup = server.url("/lbs");
        let client = Client::new();
        let api = Netease {
            client: &client,
            desktop: base,
            web: base,
            lookup: &lookup,
        };
        let mut session = Session {
            device_id: "test-device".to_owned(),
            cookies: BTreeMap::from([("MUSIC_U".to_owned(), "test-session".to_owned())]),
        };
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("曲目.flac");
        for audio in [b"audio".as_slice(), b"matched", b"uploaded"] {
            fs::write(&path, audio)?;
            api.upload(&mut session, Track::open(&path)?, 0, 3).await?;
        }
        let error = api
            .upload(&mut session, Track::open(&path)?, 0, 3)
            .await
            .expect_err("import must confirm the track");
        assert_eq!(
            error.to_string(),
            "NetEase cloud/user/song/import did not confirm the track"
        );
        fs::write(&path, b"audio")?;
        for limit in [0, 1] {
            let error = api
                .upload(&mut session, Track::open(&path)?, 0, limit)
                .await
                .expect_err("publish retry limit reached");
            assert_eq!(error.to_string(), "NetEase cloud/pub/v2 returned code 400");
        }
        let upload_path = format!("/{BUCKET}/folder%2Fobject");
        let upload_requests = [
            "/eapi/cloud/upload/check",
            "/weapi/nos/token/alloc",
            "/lbs",
            &upload_path,
            "/eapi/upload/cloud/info/v2",
            "/eapi/cloud/pub/v2",
        ];
        let mut expected = upload_requests.repeat(4);
        expected.extend(
            [
                "/eapi/cloud/upload/check",
                "/eapi/cloud/upload/check/v2",
                "/eapi/cloud/user/song/import",
            ]
            .repeat(3),
        );
        expected.extend(upload_requests.repeat(3));
        assert_eq!(*seen.lock().unwrap(), expected);
        Ok(())
    }
}
