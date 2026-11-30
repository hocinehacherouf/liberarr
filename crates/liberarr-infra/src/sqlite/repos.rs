//! Recording, transcript, diarization, summary and device-ledger ports on SQLite.
use super::{Db, now, parse_ts, storage, write_tx};
use liberarr_core::device::ports::DeviceLedger;
use liberarr_core::diarization::{Diarization, DiarizationRepo, SpeakerTurn};
use liberarr_core::recordings::{
    NewRecording, Recording, RecordingItem, RecordingRepo, RecordingStatus, Source,
};
use liberarr_core::summaries::{MeetingSummary, SummaryEditRepo, SummaryRepo, SummaryText};
use liberarr_core::transcription::{
    Segment, SegmentChange, SegmentEdit, Transcript, TranscriptEditRepo, TranscriptRepo,
    apply_edits, prepare_edits,
};
use liberarr_core::{Error, Result};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Fixed message: serde errors can quote the stored (private) content.
fn corrupt_json(col: usize) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(col, Type::Text, "invalid JSON in column".into())
}

fn parse_source(col: usize, s: &str) -> rusqlite::Result<Source> {
    match s {
        "device" => Ok(Source::Device),
        "file" => Ok(Source::File),
        _ => Err(rusqlite::Error::InvalidColumnType(
            col,
            "source".into(),
            Type::Text,
        )),
    }
}

fn path_str(p: &Path) -> Result<String> {
    p.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Storage("path is not valid UTF-8".into()))
}

/// Rows stored before duration was written still have `duration_s` NULL. Read it from the Ogg
/// Opus file and keep it. A duration already stored is left alone. A missing or unreadable
/// file must not fail the list.
///
/// shortcut: a file that never parses stays NULL and is re-read on the next list, upgrade when
/// that shows up in practice.
fn fill_missing_durations(c: &Connection, audio_dir: &Path) -> rusqlite::Result<()> {
    let missing: Vec<(i64, String)> = {
        let mut stmt =
            c.prepare("SELECT id, audio_path FROM recordings WHERE duration_s IS NULL")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (id, rel) in missing {
        let Some(seconds) = crate::files::opus_duration_from_file(&audio_dir.join(rel))
            .ok()
            .flatten()
        else {
            continue;
        };
        c.execute(
            "UPDATE recordings SET duration_s = ?2 WHERE id = ?1 AND duration_s IS NULL",
            params![id, seconds],
        )?;
    }
    Ok(())
}

impl RecordingRepo for Db {
    async fn get(&self, id: i64) -> Result<Option<Recording>> {
        let audio_dir = self.audio_dir.clone();
        self.run(move |c| {
            fill_missing_durations(c, &audio_dir)?;
            c.query_row(
                "SELECT id, title, source, source_ref, audio_path, duration_s, created_at, export_path
                 FROM recordings WHERE id = ?1",
                [id],
                |r| {
                    Ok(Recording {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        source: parse_source(2, &r.get::<_, String>(2)?)?,
                        source_ref: r.get(3)?,
                        // `join` keeps a legacy absolute value as it is.
                        audio_path: audio_dir.join(r.get::<_, String>(4)?),
                        duration_s: r.get(5)?,
                        created_at: parse_ts(6, &r.get::<_, String>(6)?)?,
                        export_path: r.get::<_, Option<String>>(7)?.map(PathBuf::from),
                    })
                },
            )
            .optional()
        })
        .await
    }

    async fn find_by_ref(&self, source_ref: &str) -> Result<Option<i64>> {
        let source_ref = source_ref.to_owned();
        self.run(move |c| {
            c.query_row(
                "SELECT id FROM recordings WHERE source_ref = ?1",
                [source_ref],
                |r| r.get(0),
            )
            .optional()
        })
        .await
    }

    async fn add(&self, new: NewRecording) -> Result<i64> {
        let audio_path = path_str(
            new.audio_path
                .strip_prefix(&self.audio_dir)
                .unwrap_or(&new.audio_path),
        )?;
        self.run(move |c| {
            c.execute(
                "INSERT INTO recordings (title, source, source_ref, audio_path, duration_s, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    new.title,
                    new.source.as_str(),
                    new.source_ref,
                    audio_path,
                    new.duration_s,
                    new.created_at.to_string()
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    async fn set_export_path(&self, id: i64, path: &Path) -> Result<()> {
        let path = path_str(path)?;
        let changed = self
            .run(move |c| {
                c.execute(
                    "UPDATE recordings SET export_path = ?2 WHERE id = ?1",
                    params![id, path],
                )
            })
            .await?;
        if changed == 0 {
            return Err(Error::NotFound("recording".into()));
        }
        Ok(())
    }

    /// A queued or running job makes it processing; else a step whose latest job failed makes it
    /// failed (so a failed optional step still shows after the jobs that follow it). The summary
    /// title wins over the recording title, and the owner's title over both.
    /// "No speech" is derived from the stored transcript, not stored on its own.
    async fn list_items(&self) -> Result<Vec<RecordingItem>> {
        let audio_dir = self.audio_dir.clone();
        self.run(move |c| {
            fill_missing_durations(c, &audio_dir)?;
            let mut stmt = c.prepare(
                "SELECT r.id, COALESCE(e.title, s.title, r.title), r.source, r.duration_s, r.created_at,
                        EXISTS (SELECT 1 FROM jobs WHERE recording_id = r.id
                                AND status IN ('queued', 'running')),
                        (SELECT f.step FROM jobs f
                         WHERE f.recording_id = r.id AND f.status = 'failed'
                           AND f.id = (SELECT MAX(id) FROM jobs
                                       WHERE recording_id = r.id AND step = f.step)
                         ORDER BY f.id DESC LIMIT 1),
                        COALESCE(trim(t.text, char(32, 9, 10, 13)) = '', 0)
                 FROM recordings r
                 LEFT JOIN summaries s ON s.recording_id = r.id
                 LEFT JOIN summary_edits e ON e.recording_id = r.id
                 LEFT JOIN transcripts t ON t.recording_id = r.id
                 ORDER BY r.created_at DESC, r.id DESC",
            )?;
            stmt.query_map([], |r| {
                let failed_step: Option<String> = r.get(6)?;
                let status = if r.get(5)? {
                    RecordingStatus::Processing
                } else if failed_step.is_some() {
                    RecordingStatus::Failed
                } else {
                    RecordingStatus::Done
                };
                Ok(RecordingItem {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    source: parse_source(2, &r.get::<_, String>(2)?)?,
                    duration_s: r.get(3)?,
                    created_at: parse_ts(4, &r.get::<_, String>(4)?)?,
                    failed_step: failed_step.filter(|_| status == RecordingStatus::Failed),
                    no_speech: status == RecordingStatus::Done && r.get(7)?,
                    status,
                })
            })?
            .collect()
        })
        .await
    }
}

/// The engine's transcript as stored, without the owner's edits.
fn read_raw_transcript(c: &Connection, recording_id: i64) -> rusqlite::Result<Option<Transcript>> {
    c.query_row(
        "SELECT engine, language, text, segments, has_timestamps FROM transcripts
         WHERE recording_id = ?1",
        [recording_id],
        |r| {
            let segments: Vec<(f64, f64, String)> =
                serde_json::from_str(&r.get::<_, String>(3)?).map_err(|_| corrupt_json(3))?;
            Ok(Transcript {
                engine: r.get(0)?,
                language: r.get(1)?,
                text: r.get(2)?,
                segments: segments
                    .into_iter()
                    .map(|(start, end, text)| Segment { start, end, text })
                    .collect(),
                has_timestamps: r.get(4)?,
            })
        },
    )
    .optional()
}

fn read_transcript_edits(c: &Connection, recording_id: i64) -> rusqlite::Result<Vec<SegmentEdit>> {
    let mut stmt = c.prepare(
        "SELECT segment, original, text FROM transcript_edits
         WHERE recording_id = ?1 ORDER BY segment",
    )?;
    stmt.query_map([recording_id], |r| {
        Ok(SegmentEdit {
            index: r.get::<_, i64>(0)? as usize,
            original: r.get(1)?,
            text: r.get(2)?,
        })
    })?
    .collect()
}

impl TranscriptRepo for Db {
    async fn save(&self, recording_id: i64, t: &Transcript) -> Result<()> {
        // Segments as `[start, end, text]` triples.
        let segments = serde_json::to_string(
            &t.segments
                .iter()
                .map(|s| (s.start, s.end, &s.text))
                .collect::<Vec<_>>(),
        )
        .map_err(storage)?;
        let t = t.clone();
        self.run(move |c| {
            let tx = write_tx(c)?;
            let old: Option<(String, String, bool)> = tx
                .query_row(
                    "SELECT text, segments, has_timestamps FROM transcripts WHERE recording_id = ?1",
                    [recording_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            // The owner's edits describe the old engine text (and what unit 0 means): a rerun that changes it makes them wrong.
            if old.is_some_and(|(text, segs, timed)| {
                text != t.text || segs != segments || timed != t.has_timestamps
            }) {
                tx.execute(
                    "DELETE FROM transcript_edits WHERE recording_id = ?1",
                    [recording_id],
                )?;
            }
            tx.execute(
                "INSERT INTO transcripts (recording_id, engine, language, text, segments, has_timestamps)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(recording_id) DO UPDATE SET engine = excluded.engine,
                   language = excluded.language, text = excluded.text,
                   segments = excluded.segments, has_timestamps = excluded.has_timestamps",
                params![recording_id, t.engine, t.language, t.text, segments, t.has_timestamps],
            )?;
            tx.commit()
        })
        .await
    }

    async fn get(&self, recording_id: i64) -> Result<Option<Transcript>> {
        Ok(self
            .get_with_edits(recording_id)
            .await?
            .map(|(raw, edits)| apply_edits(raw, &edits)))
    }
}

impl TranscriptEditRepo for Db {
    async fn get_with_edits(
        &self,
        recording_id: i64,
    ) -> Result<Option<(Transcript, Vec<SegmentEdit>)>> {
        self.run(move |c| {
            // One read transaction: a concurrent save cannot slip between the raw row and the edits.
            let tx = c.transaction()?;
            let Some(raw) = read_raw_transcript(&tx, recording_id)? else {
                return Ok(None);
            };
            let edits = read_transcript_edits(&tx, recording_id)?;
            Ok(Some((raw, edits)))
        })
        .await
    }

    async fn set_edits(&self, recording_id: i64, changes: &[SegmentChange]) -> Result<()> {
        let changes = changes.to_vec();
        // A core error cannot leave `run`: it is returned inside, and the transaction rolls back on drop.
        self.run(move |c| {
            let tx = write_tx(c)?;
            let Some(raw) = read_raw_transcript(&tx, recording_id)? else {
                return Ok(Err(Error::NotFound("transcript".into())));
            };
            let stored = read_transcript_edits(&tx, recording_id)?;
            let edits = match prepare_edits(&raw, &stored, &changes) {
                Ok(edits) => edits,
                Err(e) => return Ok(Err(e)),
            };
            for e in edits {
                if e.reverts() {
                    tx.execute(
                        "DELETE FROM transcript_edits WHERE recording_id = ?1 AND segment = ?2",
                        params![recording_id, e.index as i64],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO transcript_edits (recording_id, segment, original, text)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(recording_id, segment) DO UPDATE SET
                           original = excluded.original, text = excluded.text",
                        params![recording_id, e.index as i64, e.original, e.text],
                    )?;
                }
            }
            tx.commit()?;
            Ok(Ok(()))
        })
        .await?
    }
}

impl DiarizationRepo for Db {
    async fn get(&self, recording_id: i64) -> Result<Option<Diarization>> {
        self.run(move |c| {
            c.query_row(
                "SELECT engine, turns FROM diarizations WHERE recording_id = ?1",
                [recording_id],
                |r| {
                    let turns: Vec<(f64, f64, u32)> = serde_json::from_str(&r.get::<_, String>(1)?)
                        .map_err(|_| corrupt_json(1))?;
                    Ok(Diarization {
                        engine: r.get(0)?,
                        turns: turns
                            .into_iter()
                            .map(|(start, end, speaker)| SpeakerTurn {
                                start,
                                end,
                                speaker,
                            })
                            .collect(),
                    })
                },
            )
            .optional()
        })
        .await
    }

    async fn save(&self, recording_id: i64, d: &Diarization) -> Result<()> {
        // Turns as `[start, end, speaker]` triples.
        let turns = serde_json::to_string(
            &d.turns
                .iter()
                .map(|t| (t.start, t.end, t.speaker))
                .collect::<Vec<_>>(),
        )
        .map_err(storage)?;
        let engine = d.engine.clone();
        self.run(move |c| {
            let tx = write_tx(c)?;
            let old: Option<String> = tx
                .query_row(
                    "SELECT turns FROM diarizations WHERE recording_id = ?1",
                    [recording_id],
                    |r| r.get(0),
                )
                .optional()?;
            // Speakers are renumbered on every run: names of another numbering would mislead.
            if old.is_some_and(|o| o != turns) {
                tx.execute(
                    "DELETE FROM speaker_names WHERE recording_id = ?1",
                    [recording_id],
                )?;
            }
            tx.execute(
                "INSERT INTO diarizations (recording_id, engine, turns) VALUES (?1, ?2, ?3)
                 ON CONFLICT(recording_id) DO UPDATE SET engine = excluded.engine,
                   turns = excluded.turns",
                params![recording_id, engine, turns],
            )?;
            tx.commit()
        })
        .await
    }

    async fn requested_speakers(&self, recording_id: i64) -> Result<Option<u32>> {
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT requested_speakers FROM speaker_settings WHERE recording_id = ?1",
                [recording_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
        })
        .await
    }

    async fn set_requested_speakers(&self, recording_id: i64, n: Option<u32>) -> Result<()> {
        self.run(move |c| {
            c.execute(
                "INSERT INTO speaker_settings (recording_id, requested_speakers) VALUES (?1, ?2)
                 ON CONFLICT(recording_id) DO UPDATE SET
                   requested_speakers = excluded.requested_speakers",
                params![recording_id, n],
            )?;
            Ok(())
        })
        .await
    }

    async fn names(&self, recording_id: i64) -> Result<BTreeMap<u32, String>> {
        self.run(move |c| {
            let mut stmt =
                c.prepare("SELECT speaker, name FROM speaker_names WHERE recording_id = ?1")?;
            stmt.query_map([recording_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .await
    }

    async fn set_name(&self, recording_id: i64, speaker: u32, name: Option<&str>) -> Result<()> {
        let name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        self.run(move |c| {
            match name {
                Some(name) => c.execute(
                    "INSERT INTO speaker_names (recording_id, speaker, name) VALUES (?1, ?2, ?3)
                     ON CONFLICT(recording_id, speaker) DO UPDATE SET name = excluded.name",
                    params![recording_id, speaker, name],
                )?,
                None => c.execute(
                    "DELETE FROM speaker_names WHERE recording_id = ?1 AND speaker = ?2",
                    params![recording_id, speaker],
                )?,
            };
            Ok(())
        })
        .await
    }
}

fn read_summary(c: &Connection, recording_id: i64) -> rusqlite::Result<Option<MeetingSummary>> {
    c.query_row(
        "SELECT title, summary_md, mindmap, actions FROM summaries WHERE recording_id = ?1",
        [recording_id],
        summary_row,
    )
    .optional()
}

fn summary_row(r: &rusqlite::Row) -> rusqlite::Result<MeetingSummary> {
    Ok(MeetingSummary {
        title: r.get(0)?,
        summary_md: r.get(1)?,
        mindmap: r.get(2)?,
        actions: serde_json::from_str(&r.get::<_, String>(3)?).map_err(|_| corrupt_json(3))?,
    })
}

impl SummaryEditRepo for Db {
    async fn get_with_edit(
        &self,
        recording_id: i64,
    ) -> Result<Option<(MeetingSummary, Option<SummaryText>)>> {
        self.run(move |c| {
            let tx = c.transaction()?;
            let Some(generated) = read_summary(&tx, recording_id)? else {
                return Ok(None);
            };
            let edit = tx
                .query_row(
                    "SELECT title, summary_md FROM summary_edits WHERE recording_id = ?1",
                    [recording_id],
                    |r| {
                        Ok(SummaryText {
                            title: r.get(0)?,
                            summary_md: r.get(1)?,
                        })
                    },
                )
                .optional()?;
            Ok(Some((generated, edit)))
        })
        .await
    }

    async fn set_edit(
        &self,
        recording_id: i64,
        generated: &SummaryText,
        current: &SummaryText,
        edit: &SummaryText,
    ) -> Result<()> {
        let (generated, current, edit) = (generated.clone(), current.clone(), edit.clone());
        self.run(move |c| {
            let tx = write_tx(c)?;
            let Some(stored) = read_summary(&tx, recording_id)? else {
                return Ok(Err(Error::NotFound("summary".into())));
            };
            if stored.title != generated.title || stored.summary_md != generated.summary_md {
                return Ok(Err(Error::Conflict("summary".into())));
            }
            let shown = tx
                .query_row(
                    "SELECT title, summary_md FROM summary_edits WHERE recording_id = ?1",
                    [recording_id],
                    |r| {
                        Ok(SummaryText {
                            title: r.get(0)?,
                            summary_md: r.get(1)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_else(|| generated.clone());
            if shown != current {
                return Ok(Err(Error::Conflict("summary".into())));
            }
            if edit == generated {
                tx.execute(
                    "DELETE FROM summary_edits WHERE recording_id = ?1",
                    [recording_id],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO summary_edits (recording_id, title, summary_md) VALUES (?1, ?2, ?3)
                     ON CONFLICT(recording_id) DO UPDATE SET title = excluded.title,
                       summary_md = excluded.summary_md",
                    params![recording_id, edit.title, edit.summary_md],
                )?;
            }
            tx.commit()?;
            Ok(Ok(()))
        })
        .await?
    }
}

impl SummaryRepo for Db {
    async fn save(&self, recording_id: i64, s: &MeetingSummary) -> Result<()> {
        let actions = serde_json::to_string(&s.actions).map_err(storage)?;
        let s = s.clone();
        self.run(move |c| {
            let tx = write_tx(c)?;
            let old: Option<(String, String)> = tx
                .query_row(
                    "SELECT title, summary_md FROM summaries WHERE recording_id = ?1",
                    [recording_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            // Actions and mind map are not editable, so a change there keeps the owner's text.
            if old.is_some_and(|(title, md)| title != s.title || md != s.summary_md) {
                tx.execute(
                    "DELETE FROM summary_edits WHERE recording_id = ?1",
                    [recording_id],
                )?;
            }
            tx.execute(
                "INSERT INTO summaries (recording_id, title, summary_md, mindmap, actions)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(recording_id) DO UPDATE SET title = excluded.title,
                   summary_md = excluded.summary_md, mindmap = excluded.mindmap,
                   actions = excluded.actions",
                params![recording_id, s.title, s.summary_md, s.mindmap, actions],
            )?;
            tx.commit()
        })
        .await
    }

    async fn get(&self, recording_id: i64) -> Result<Option<MeetingSummary>> {
        self.run(move |c| {
            c.query_row(
                "SELECT COALESCE(e.title, s.title), COALESCE(e.summary_md, s.summary_md),
                        s.mindmap, s.actions
                 FROM summaries s
                 LEFT JOIN summary_edits e ON e.recording_id = s.recording_id
                 WHERE s.recording_id = ?1",
                [recording_id],
                summary_row,
            )
            .optional()
        })
        .await
    }

    async fn set_action_done(
        &self,
        recording_id: i64,
        index: usize,
        action: &str,
        done: bool,
    ) -> Result<bool> {
        let Ok(index) = i64::try_from(index) else {
            return Ok(false);
        };
        let action = action.to_owned();
        self.run(move |c| {
            // One statement: a concurrent toggle or summary save cannot interleave with it.
            let n = c.execute(
                "UPDATE summaries
                 SET actions = json_set(actions, '$[' || ?2 || '].done', json(?3))
                 WHERE recording_id = ?1 AND json_extract(actions, '$[' || ?2 || '].action') = ?4",
                params![
                    recording_id,
                    index,
                    if done { "true" } else { "false" },
                    action
                ],
            )?;
            Ok(n == 1)
        })
        .await
    }

    async fn open_actions(&self) -> Result<u32> {
        // `done` is absent or false on an open action, so `IS NOT 1` counts both.
        self.run(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM summaries s, json_each(s.actions) a
                 WHERE json_extract(a.value, '$.done') IS NOT 1",
                [],
                |r| r.get(0),
            )
        })
        .await
    }
}

impl DeviceLedger for Db {
    async fn known(&self, serial_hash: &str) -> Result<HashSet<u32>> {
        let serial_hash = serial_hash.to_owned();
        self.run(move |c| {
            let mut stmt =
                c.prepare("SELECT session_id FROM device_sessions WHERE serial_hash = ?1")?;
            stmt.query_map([serial_hash], |r| r.get(0))?.collect()
        })
        .await
    }

    async fn record(
        &self,
        serial_hash: &str,
        session: u32,
        size: u32,
        recording_id: i64,
    ) -> Result<()> {
        let serial_hash = serial_hash.to_owned();
        self.run(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO device_sessions
                   (serial_hash, session_id, size, recording_id, pulled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![serial_hash, session, size, recording_id, now()],
            )?;
            Ok(())
        })
        .await
    }
}

impl Db {
    /// When a device session was last pulled (`liberarr status`).
    pub async fn last_pull(&self) -> Result<Option<jiff::Timestamp>> {
        let last: Option<String> = self
            .run(|c| {
                c.query_row("SELECT MAX(pulled_at) FROM device_sessions", [], |r| {
                    r.get(0)
                })
            })
            .await?;
        last.map(|s| s.parse().map_err(storage)).transpose()
    }
}
