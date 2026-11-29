//! Auto-download моделей GigaAM-V4 e2e_rnnt.
//!
//! При первом запуске (если `model_path` пустой) — качаем 4 файла
//! (`encoder.int8.onnx`, `decoder.onnx`, `joiner.onnx`, `tokens.txt`)
//! из официального экспорта k2-fsa под sherpa-onnx (Hugging Face) +
//! `silero_vad.onnx` из релизов sherpa-onnx. Всё кладётся в `<exe_dir>/models/`.
//! Если все файлы уже есть и нужной версии — skip.
//!
//! e2e_rnnt голова: пунктуация и регистр встроены в модель; ru + en.

use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::info;

/// Дата экспорта модели — информационное поле `ModelStatus.release_tag`.
pub const MODEL_RELEASE_TAG: &str = "2026-11-28";

/// Базовая директория файлов модели: официальный экспорт k2-fsa под sherpa-onnx.
/// При обновлении моделей — bump здесь и сверить размеры/SHA256 ниже.
const MODEL_RELEASE_BASE_URL: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-transducer-punct-giga-am-v4-ru-en-2026-11-28/resolve/main";

/// SileroVad лежит отдельно от ASR-модели — берём из релизов sherpa-onnx.
const SILERO_VAD_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx";

/// File name as it appears in the release → where it's stored locally.
/// e2e_rnnt голова: 1025-token BPE vocab, пунктуация встроенная.
const MODEL_FILES: &[&str] = &[
    "encoder.int8.onnx",
    "decoder.onnx",
    "joiner.onnx",
    "tokens.txt",
    "silero_vad.onnx",
];

/// Файлы прежнего (стороннего) источника. После успешной загрузки нового
/// набора удаляем: они больше не используются, а их наличие в каталоге ломает
/// автопоиск — `discover_model_files` берёт первый попавшийся `*encoder*.onnx`
/// и может собрать энкодер от одного экспорта с декодером от другого.
const LEGACY_FILES: &[&str] = &[
    "gigaam_v3_e2e_rnnt_encoder_int8.onnx",
    "gigaam_v3_e2e_rnnt_decoder.onnx",
    "gigaam_v3_e2e_rnnt_joint.onnx",
    "gigaam_v3_e2e_rnnt_tokens.txt",
];

/// Точные размеры файлов. Сравнение идёт на равенство, а не «не меньше»:
/// у v3 и v4 одинаковые имена файлов, поэтому старую версию нужно
/// надёжно отличать от новой (v3-энкодер 224 570 820 байт, v4 — 240 077 125).
const MODEL_FILE_SIZES: &[(&str, u64)] = &[
    ("encoder.int8.onnx", 240_077_125),
    ("decoder.onnx", 4_600_143),
    ("joiner.onnx", 2_712_927),
    ("tokens.txt", 9_982),
    ("silero_vad.onnx", 643_854),
];

/// SHA256 (hex) для каждого файла. Пустая строка = пропустить проверку.
const MODELS_SHA256: &[(&str, &str)] = &[
    (
        "encoder.int8.onnx",
        "fb46dc31e87e4984dae9a2505dceb2cb9bf7b45dc12992dd09425dc0a773ce9d",
    ),
    (
        "decoder.onnx",
        "af4b2b18119edd8886f7f1707e425fdf6d33b04fecee10694946c097b75073d2",
    ),
    (
        "joiner.onnx",
        "5dd00da87105cefba92ee239a04d6e1fdb8b22c3e8240223aa435da732828aee",
    ),
    (
        "tokens.txt",
        "4af4f59269ff664ea6a55838b12fa0cb5e07bd5e019202b4d38b3fbc9275e923",
    ),
    (
        "silero_vad.onnx",
        "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
    ),
];

/// Ожидаемый размер файла из `MODEL_FILE_SIZES`; 0, если записи нет
/// (тогда проверка отключается — см. тест на согласованность таблиц).
fn expected_size(name: &str) -> u64 {
    MODEL_FILE_SIZES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, s)| *s)
        .unwrap_or(0)
}

/// Удалить файлы прежнего источника (см. `LEGACY_FILES`), если они есть.
/// Вызывается и до проверки статуса: иначе при уже скачанном новом наборе
/// старые файлы остались бы рядом, а `discover_model_files` берёт первый
/// попавшийся `*encoder*.onnx` и может смешать два экспорта.
pub fn remove_legacy(model_dir: &Path) {
    for name in LEGACY_FILES {
        let stale = model_dir.join(name);
        if stale.is_file() {
            match std::fs::remove_file(&stale) {
                Ok(()) => info!("model: removed legacy file {name}"),
                Err(e) => tracing::warn!("model: remove legacy {}: {e}", stale.display()),
            }
        }
    }
}

/// Суммарный ожидаемый размер набора файлов — для лога о загрузке.
pub fn expected_bytes(files: &[ModelFile]) -> u64 {
    files.iter().map(|f| expected_size(&f.name)).sum()
}

/// Результат проверки модели.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStatus {
    /// Директория где модели должны лежать.
    pub model_dir: PathBuf,
    /// Найденные файлы (имя → размер в байтах).
    pub present: Vec<ModelFile>,
    /// Отсутствующие или битые.
    pub missing: Vec<ModelFile>,
    /// Суммарный размер скачанного.
    pub total_bytes: u64,
    /// URL, откуда качаем.
    pub release_url: String,
    /// Тег Release'а.
    pub release_tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelFile {
    pub name: String,
    pub size: u64,
}

/// Проверить статус модели. Не качает — только файловая система.
/// Size-only check (без SHA256): ~0.1ms на вызов. Полная SHA256-проверка
/// делается в `download_all` сразу после скачивания — там она нужна для
/// целостности скачанного файла. Здесь верифицировать диск не нужно: после
/// успешного download файлы считаются валидными, и любая последующая
/// порча — это уже не наш сценарий.
pub fn check_status(model_dir: &Path) -> ModelStatus {
    let mut present = Vec::new();
    let mut missing = Vec::new();
    let mut total = 0u64;
    for name in MODEL_FILES {
        let path = model_dir.join(name);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let expected = expected_size(name);
        if expected > 0 && size == expected {
            present.push(ModelFile {
                name: name.to_string(),
                size,
            });
            total += size;
        } else {
            missing.push(ModelFile {
                name: name.to_string(),
                size: 0,
            });
        }
    }
    ModelStatus {
        model_dir: model_dir.to_path_buf(),
        present,
        missing,
        total_bytes: total,
        release_url: MODEL_RELEASE_BASE_URL.to_string(),
        release_tag: MODEL_RELEASE_TAG.to_string(),
    }
}

/// Скачать все отсутствующие файлы. `progress` вызывается после
/// каждого скачанного файла: (downloaded, total).
pub async fn download_all<F>(
    model_dir: &Path,
    mirror: Option<&str>,
    mut progress: F,
) -> AppResult<ModelStatus>
where
    F: FnMut(u64, u64) + Send,
{
    std::fs::create_dir_all(model_dir)
        .map_err(|e| AppError::Other(format!("create model dir {}: {e}", model_dir.display())))?;

    let status = check_status(model_dir);
    let total_bytes: u64 = status.missing.iter().map(|m| expected_size(&m.name)).sum();
    let mut downloaded: u64 = 0;

    for file in &status.missing {
        let url = if file.name == "silero_vad.onnx" {
            SILERO_VAD_URL.to_string()
        } else {
            format!("{MODEL_RELEASE_BASE_URL}/{}", file.name)
        };
        let target = model_dir.join(&file.name);
        let expected = expected_size(&file.name);
        info!(
            "model: downloading {} ({} bytes) from {}",
            file.name, expected, url
        );
        download_file(&url, &target, mirror).await?;
        let actual = std::fs::metadata(&target)
            .map_err(|e| AppError::Other(format!("stat {}: {e}", target.display())))?
            .len();
        let expected = expected_size(&file.name);
        if actual != expected {
            return Err(AppError::Other(format!(
                "downloaded file {} is {} bytes, expected {}",
                file.name, actual, expected
            )));
        }
        let expected_sha = MODELS_SHA256
            .iter()
            .find(|(n, _)| *n == file.name)
            .map(|(_, h)| *h)
            .unwrap_or("");
        if !expected_sha.is_empty() {
            if let Err(e) = verify_sha256(&target, expected_sha) {
                // Hash mismatch — удаляем файл, иначе следующий run
                // примет его за валидный (size check не отличит).
                let _ = std::fs::remove_file(&target);
                return Err(e);
            }
        }
        downloaded += actual;
        progress(downloaded, total_bytes);
    }

    // Набор скачан целиком и проверен SHA256 — можно убрать файлы прежнего
    // источника (см. LEGACY_FILES). При ошибке выше мы сюда не доходим,
    // поэтому валидный старый набор не теряется.
    remove_legacy(model_dir);

    Ok(check_status(model_dir))
}

/// Скачать один файл через `reqwest`. При ошибке — через зеркало (если задано).
async fn download_file(url: &str, target: &Path, mirror: Option<&str>) -> AppResult<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60 * 30))
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Other(format!("http client: {e}")))?;
    let bytes = crate::ytdlp::fetch_bytes(&client, url, mirror).await?;
    // Пишем через tmp + rename для атомарности.
    let tmp = target.with_extension("tmp");
    std::fs::write(&tmp, &bytes)
        .map_err(|e| AppError::Other(format!("write {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, target)
        .map_err(|e| AppError::Other(format!("rename {}: {e}", target.display())))?;
    Ok(())
}

/// Дефолтная директория для моделей: `<data_root>/models` (рядом с .exe).
pub fn default_model_dir() -> PathBuf {
    crate::paths::model_dir()
}

/// Streaming SHA256, чтобы не грузить encoder (~319 MB) в память.
pub(crate) fn verify_sha256(target: &Path, expected_hex: &str) -> AppResult<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(target)
        .map_err(|e| AppError::Other(format!("open {}: {e}", target.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| AppError::Other(format!("read {}: {e}", target.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let actual_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if !actual_hex.eq_ignore_ascii_case(expected_hex) {
        return Err(AppError::Other(format!(
            "sha256 mismatch for {}: expected {}, got {}",
            target.display(),
            expected_hex,
            actual_hex
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir_like() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "gigaam-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn status_reports_missing_files() {
        let tmp = tempdir_like();
        let s = check_status(&tmp);
        assert_eq!(s.present.len(), 0);
        assert_eq!(s.missing.len(), 5);
        assert_eq!(s.total_bytes, 0);
        assert!(s.release_url.contains("huggingface.co"));
        assert!(!s.release_tag.is_empty());
    }

    #[test]
    fn status_skips_partial_files() {
        let tmp = tempdir_like();
        // 1 KB encoder — не совпадает с ожидаемым размером, уходит в missing.
        std::fs::write(tmp.join("encoder.int8.onnx"), vec![0u8; 1024]).unwrap();
        let s = check_status(&tmp);
        assert_eq!(s.missing.len(), 5);
    }

    #[test]
    fn status_ignores_unknown_files() {
        let tmp = tempdir_like();
        std::fs::write(tmp.join("extra.txt"), b"junk").unwrap();
        let s = check_status(&tmp);
        assert_eq!(s.present.len(), 0);
        // MODEL_FILES содержит 5 файлов (4 модели + SileroVAD); посторонний
        // файл не считается ни present, ни missing. Было 4 — ассерт отстал
        // от списка, когда в него добавили VAD.
        assert_eq!(s.missing.len(), 5);
    }

    #[test]
    fn sha256_matches_known_string() {
        // SHA256("hello")
        const EXPECTED: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let tmp = tempdir_like();
        let f = tmp.join("h.bin");
        std::fs::write(&f, b"hello").unwrap();
        verify_sha256(&f, EXPECTED).unwrap();
    }

    #[test]
    fn sha256_rejects_mismatch() {
        let tmp = tempdir_like();
        let f = tmp.join("h.bin");
        std::fs::write(&f, b"hello").unwrap();
        let wrong = "0".repeat(64);
        assert!(verify_sha256(&f, &wrong).is_err());
    }

    #[test]
    fn sha256_skips_empty_expected() {
        // Пустой expected_hex — opt-out из проверки (для override'а без хеша).
        let tmp = tempdir_like();
        let f = tmp.join("h.bin");
        std::fs::write(&f, b"hello").unwrap();
        verify_sha256(&f, "").unwrap();
    }

    /// Регрессия на переход v3 → v4: у них одинаковые имена файлов, поэтому
    /// размеры старого набора обязаны отличаться от ожидаемых — иначе старый
    /// файл будет принят за новый и модель не перекачается.
    #[test]
    fn previous_version_sizes_differ_from_expected() {
        let v3_sizes: &[(&str, u64)] = &[
            ("encoder.int8.onnx", 224_570_820),
            ("decoder.onnx", 4_600_132),
            ("joiner.onnx", 2_712_896),
            ("tokens.txt", 13_354),
        ];
        for (name, v3_size) in v3_sizes {
            let expected = expected_size(name);
            assert!(expected > 0, "no MODEL_FILE_SIZES entry for {name}");
            assert_ne!(expected, *v3_size, "{name}: v3 size must differ from v4");
        }
    }

    /// Имена в трёх таблицах (MODEL_FILES / MODEL_FILE_SIZES / MODELS_SHA256)
    /// должны совпадать: при расхождении проверка молча отключается —
    /// `expected_size` вернёт 0, и файл будет считаться присутствующим всегда.
    #[test]
    fn size_and_hash_tables_cover_every_model_file() {
        for name in MODEL_FILES {
            assert!(expected_size(name) > 0, "no MODEL_FILE_SIZES entry for {name}");
            let hash = MODELS_SHA256
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, h)| *h)
                .unwrap_or_else(|| panic!("no MODELS_SHA256 entry for {name}"));
            assert_eq!(hash.len(), 64, "sha256 for {name} is not 64 hex chars");
        }
    }
}
