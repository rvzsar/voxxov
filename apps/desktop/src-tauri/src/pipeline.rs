//! Главный пайплайн: enqueue → metadata → download → audio → transcribe → done.

use crate::asr::{self, StageTimings, TimedSegment};
use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use crate::ffmpeg::FfmpegRunner;
use crate::models;
use crate::paths;
use crate::state::AppState;
use crate::types::{Job, JobSource, JobStage, JobUpdate, MediaInfo, Progress};
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::time::Instant;

async fn ensure_asr_model(state: &AppState, job_id: &str) -> AppResult<PathBuf> {
    // User-configured path имеет приоритет.
    let user_dir = state.config().asr.model_dir.clone();
    if !user_dir.is_empty() {
        return Ok(PathBuf::from(user_dir));
    }
    let dir = models::default_model_dir();
    models::remove_legacy(&dir);
    let status = models::check_status(&dir);
    if status.missing.is_empty() {
        return Ok(dir);
    }
    state.log_line(
        job_id,
        format!(
            "ASR: downloading {} file(s) (~{} MB) from Hugging Face: {}",
            status.missing.len(),
            models::expected_bytes(&status.missing) / 1_000_000,
            status.release_tag
        ),
    );
    let mirror = state.config().download.mirror_prefix.clone();
    models::download_all(&dir, mirror.as_deref(), |downloaded, total| {
        // Per-file callback, межфайловый прогресс не виден — только лог.
        tracing::info!("model: {} / {} bytes", downloaded, total);
    })
    .await?;
    Ok(dir)
}

pub async fn run_job(state: AppState, cfg: AppConfig, job: Job) -> AppResult<()> {
    let id = job.id.clone();
    let token = state.register_token(&id);

    let result = run_inner(&state, &cfg, &job, token.clone()).await;

    match result {
        Ok((transcript_path, preview, timings)) => {
            state.update_job(
                &id,
                JobUpdate {
                    stage: Some(JobStage::Done),
                    progress: Some(Progress {
                        pct: 1.0,
                        label: timings.summary_ru(),
                        speed: None,
                        eta: None,
                    }),
                    finished_at: Some(Utc::now().to_rfc3339()),
                    transcript_path: Some(transcript_path.to_string_lossy().to_string()),
                    transcript_preview: Some(preview.clone()),
                    error: None,
                    media: None,
                },
            );
            let _ = state.events.send(crate::types::BackendEvent::JobDone {
                id: id.clone(),
                transcript_path: transcript_path.to_string_lossy().to_string(),
                preview,
            });
        }
        Err(e) => {
            let (stage, error_msg) = if matches!(e, AppError::Cancelled) {
                (JobStage::Cancelled, "cancelled by user".to_string())
            } else {
                (JobStage::Failed, e.to_string())
            };
            state.update_job(
                &id,
                JobUpdate {
                    stage: Some(stage),
                    progress: Some(Progress {
                        pct: 1.0,
                        label: stage_label(&stage).into(),
                        speed: None,
                        eta: None,
                    }),
                    finished_at: Some(Utc::now().to_rfc3339()),
                    error: Some(error_msg.clone()),
                    ..Default::default()
                },
            );
            if !matches!(e, AppError::Cancelled) {
                let _ = state.events.send(crate::types::BackendEvent::JobFailed {
                    id: id.clone(),
                    error: error_msg,
                });
            }
        }
    }
    Ok(())
}

async fn run_inner(
    state: &AppState,
    cfg: &AppConfig,
    job: &Job,
    token: tokio_util::sync::CancellationToken,
) -> AppResult<(PathBuf, String, StageTimings)> {
    let started = Instant::now();
    let mut timings = StageTimings::default();

    let ffmpeg = FfmpegRunner::resolve(None)?;

    let workdir = paths::job_workdir(&job.id);
    std::fs::create_dir_all(&workdir)?;

    // 1-2) Metadata + source file (URL → yt-dlp, local → direct).
    let (media, source_file) = if job.source == JobSource::LocalFile {
        let path = PathBuf::from(&job.url);
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        let media = MediaInfo {
            id: String::new(),
            url: job.url.clone(),
            title: name,
            uploader: None,
            duration_sec: None,
            thumbnail: None,
        };
        state.update_job(
            &job.id,
            JobUpdate {
                media: Some(media.clone()),
                progress: Some(Progress {
                    // Стадия завершена; общий прогресс (0-5%) считает frontend.
                    pct: 1.0,
                    label: format!("Локальный файл: {}", media.title),
                    speed: None,
                    eta: None,
                }),
                ..Default::default()
            },
        );
        (media, path)
    } else {
        state.set_stage(&job.id, JobStage::FetchingMetadata, "Получаем метаданные…");
        let t = Instant::now();
        let media = crate::ytdlp::YtDlpRunner::fetch_metadata(
            &job.url,
            cfg.download.mirror_prefix.as_deref(),
        )
        .await?;
        timings.metadata_sec = Some(t.elapsed().as_secs_f32());
        state.update_job(
            &job.id,
            JobUpdate {
                media: Some(media.clone()),
                progress: Some(Progress {
                    // Стадия завершена; общий прогресс (0-5%) считает frontend.
                    pct: 1.0,
                    label: format!("{} · {}", media.title, short_dur(media.duration_sec)),
                    speed: None,
                    eta: None,
                }),
                ..Default::default()
            },
        );
        state.set_stage(&job.id, JobStage::Downloading, "Скачиваем видео…");
        let t = Instant::now();
        let downloaded = crate::ytdlp::YtDlpRunner::download(
            &state,
            &job.id,
            &job.url,
            &workdir,
            cfg,
            token.clone(),
        )
        .await?;
        timings.download_sec = Some(t.elapsed().as_secs_f32());
        (media, downloaded)
    };

    // 3) Extract audio через ffmpeg.
    let audio_wav = workdir.join("audio.wav");
    let input_size_bytes = std::fs::metadata(&source_file).map(|m| m.len()).ok();
    {
        state.set_stage(&job.id, JobStage::ExtractingAudio, "Извлекаем аудио…");
        let in_p = source_file;
        let out_p = audio_wav.clone();
        let sr = cfg.asr.sample_rate;
        let st2 = state.clone();
        let id2 = job.id.clone();
        let t = Instant::now();
        ffmpeg
            .extract_audio(&in_p, &out_p, sr, token.clone(), move |line| {
                st2.log_line(&id2, format!("ffmpeg: {line}"))
            })
            .await?;
        timings.extract_sec = t.elapsed().as_secs_f32();
        // W4: extract throughput в MB/s.
        if let (Some(size), true) = (input_size_bytes, timings.extract_sec > 0.0) {
            timings.extract_mb_per_sec = Some((size as f32 / 1_000_000.0) / timings.extract_sec);
        }
    }

    // 4) Transcribe.
    state.set_stage(&job.id, JobStage::Transcribing, "Распознаём речь…");
    let model_path = ensure_asr_model(&state, &job.id).await?;
    // Acquire ASR permit (cancellable). При приоритете CPU — только один
    // ASR-декод за раз, остальные ждут в FIFO-очереди.
    let _permit = match tokio::select! {
        res = state.asr_permits.acquire() => res,
        _ = token.cancelled() => return Err(AppError::Cancelled),
    } {
        Ok(p) => p,
        Err(e) => return Err(AppError::Asr(format!("asr semaphore closed: {e}"))),
    };
    let t = Instant::now();
    let transcription = asr::transcribe(
        &state.clone(),
        &job.id,
        &audio_wav,
        &model_path.to_string_lossy(),
        &cfg.asr,
        token.clone(),
    )
    .await?;
    timings.transcribe_sec = t.elapsed().as_secs_f32();
    // W3: RTF и throughput — из длительности WAV (16kHz mono s16le, header=44 bytes).
    let audio_duration_sec = wav_duration_sec(&audio_wav, cfg.asr.sample_rate);
    if let Some(d) = audio_duration_sec {
        if d > 0.0 {
            timings.asr_rtf = Some(timings.transcribe_sec / d);
        }
        if timings.transcribe_sec > 0.0 {
            timings.asr_throughput = Some(d * cfg.asr.sample_rate as f32 / timings.transcribe_sec);
        }
    }
    let text = transcription.text;
    let segments = transcription.segments;

    // 5) Write outputs (txt/srt/json) в ту же workdir, что и source/audio.
    // Так все артефакты задачи лежат в одной папке — можно скопировать
    // целиком через save_job.
    std::fs::create_dir_all(&workdir)?;
    let mut last_path: Option<PathBuf> = None;
    for fmt in &cfg.output.formats {
        let path = workdir.join(format!("transcript.{fmt}"));
        let body = match fmt.as_str() {
            "txt" => {
                if segments.is_empty() {
                    // No timestamps from ASR (cmd: fallback) — write raw.
                    text.clone()
                } else {
                    text_to_txt_from_segments(&segments)
                }
            }
            "srt" => {
                if segments.is_empty() {
                    text_to_srt_fallback(&text)
                } else {
                    text_to_srt_from_segments(&segments)
                }
            }
            "json" => segments_to_json(&media, &text, &segments),
            _ => text.clone(),
        };
        std::fs::write(&path, body)?;
        last_path = Some(path);
    }

    // Полный текст (без обрезки) — UI сам обрежет при показе.

    // Если задан [output].dir — продублировать транскрипты туда. Основные
    // артефакты остаются в workdir (save_job/reveal работают как раньше).
    if !cfg.output.dir.trim().is_empty() {
        let out_dir = PathBuf::from(cfg.output.dir.trim());
        if let Err(e) = std::fs::create_dir_all(&out_dir) {
            state.log_line(&job.id, format!("output dir: create {}: {e}", out_dir.display()));
        } else {
            for fmt in &cfg.output.formats {
                let src = workdir.join(format!("transcript.{fmt}"));
                let dst = out_dir.join(format!("transcript.{fmt}"));
                if let Err(e) = std::fs::copy(&src, &dst) {
                    state.log_line(&job.id, format!("output dir: copy {}: {e}", dst.display()));
                }
            }
        }
    }

    timings.total_sec = started.elapsed().as_secs_f32();
    // Per-stage timings в <workdir>/bench.json. Пишем best-effort:
    // ошибка сериализации/I-O не должна ломать успешный job.
    if let Ok(json) = serde_json::to_vec_pretty(&timings) {
        let _ = std::fs::write(workdir.join("bench.json"), json);
    }

    Ok((
        last_path.unwrap_or(workdir.join("transcript.txt")),
        text,
        timings,
    ))
}

/// Длительность WAV в секундах по `data`-chunk size.
/// Поддерживает стандартный 44-байтный header (PCM s16le, наш случай)
/// и вариант с `LIST`-chunk до `data` (44 + 8 + N байт). Если `data` не
/// найден в первом 4 KiB header'а — возвращаем None (fallback на file_size).
fn wav_duration_sec(path: &Path, sample_rate: u32) -> Option<f32> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    for i in 0..n.saturating_sub(8) {
        if &buf[i..i + 4] == b"data" {
            let size = u32::from_le_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]]);
            return Some(size as f32 / (sample_rate as f32 * 2.0));
        }
    }
    // Fallback: file_size − 44 (для 16kHz mono s16le это 32000 bytes/sec).
    let size = std::fs::metadata(path).ok()?.len();
    if size < 44 {
        return None;
    }
    Some((size - 44) as f32 / (sample_rate as f32 * 2.0))
}

fn stage_label(s: &JobStage) -> &'static str {
    match s {
        JobStage::Done => "Готово",
        JobStage::Failed => "Ошибка",
        JobStage::Cancelled => "Отменено",
        _ => "",
    }
}

fn text_to_srt_fallback(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    // Без per-token timestamps (cmd_fallback): оценка ~150 симв/мин.
    let duration_sec = ((text.len() as f64 / 150.0) * 60.0).ceil() as u64;
    let end = format_srt_time(duration_sec);
    format!("1\n00:00:00,000 --> {end}\n{text}\n")
}

fn text_to_srt_from_segments(segments: &[TimedSegment]) -> String {
    let mut out = String::new();
    for (i, seg) in segments.iter().enumerate() {
        if seg.text.is_empty() {
            continue;
        }
        let start = format_srt_time_f(seg.start_sec);
        let end = format_srt_time_f(seg.end_sec.max(seg.start_sec + 0.05));
        let text = &seg.text;
        out.push_str(&format!("{i}\n{start} --> {end}\n{text}\n\n"));
    }
    out
}

/// Человеко-читаемая TXT-расшифровка: одна строка на сегмент с
/// `[start.s - end.s] текст` (секунды с 2 знаками после запятой).
fn text_to_txt_from_segments(segments: &[TimedSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "  [{:.2} - {:.2}] {}\n",
            seg.start_sec, seg.end_sec, text,
        ));
    }
    out
}

fn segments_to_json(media: &MediaInfo, text: &str, segments: &[TimedSegment]) -> String {
    let segs: Vec<String> = segments
        .iter()
        .map(|s| {
            // serde_json::Value::String экранирует кавычки/backslash/etc.
            format!(
                "{{\"start\":{:.3},\"end\":{:.3},\"text\":{}}}",
                s.start_sec,
                s.end_sec,
                serde_json::Value::String(s.text.clone()),
            )
        })
        .collect();
    format!(
        "{{\"title\":{},\"id\":{},\"text\":{},\"segments\":[{}]}}\n",
        serde_json::Value::String(media.title.clone()),
        serde_json::Value::String(media.id.clone()),
        serde_json::Value::String(text.to_string()),
        segs.join(","),
    )
}

fn format_srt_time(total_sec: u64) -> String {
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    format!("{h:02}:{m:02}:{s:02},000")
}

fn format_srt_time_f(total_sec: f32) -> String {
    let total_ms = (total_sec.max(0.0) * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1000) % 60;
    let ms = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn short_dur(s: Option<u64>) -> String {
    let s = match s {
        Some(s) => s,
        None => return String::new(),
    };
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}
