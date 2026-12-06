//! Cited Q&A over the corpus.
//!
//! Fail-soft: when generation is unavailable, returns retrieved excerpts with
//! source references so the caller still gets useful context.

use crate::access::Actor;
use crate::llm::{self, GenerationBackend};
use crate::search::{self, SearchHit};
use anyhow::Result;
use postgres::GenericClient;

#[derive(Debug, serde::Serialize)]
pub struct AskAnswer {
    pub question: String,
    pub answer: String,
    pub model: String,
    pub local: bool,
    pub cited: bool,
    pub sources: Vec<SourceRef>,
    /// Why the semantic half of the retrieval did not run: no embedding
    /// backend, or the embed or the vector query failed. Not sent.
    #[serde(skip)]
    pub semantic_skipped: Option<String>,
    /// The model error when `answer` is the fail-soft listing. Not sent.
    #[serde(skip)]
    pub generation_error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceRef {
    pub conversation_id: i64,
    pub session_id: uuid::Uuid,
    pub project_name: Option<String>,
    pub snippet: String,
    /// The cited message, so a client can open the session at it. Only for
    /// message hits: a memory or instruction hit keeps its own id elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
}

/// The message a hit cites, when the hit is a message (lexical or semantic).
fn cited_message(h: &SearchHit) -> Option<i64> {
    match h.kind {
        "lexical" | "semantic" => h.message_id,
        _ => None,
    }
}

/// Build excerpt text with [n] citation labels from hits.
fn build_excerpts(hits: &[SearchHit]) -> (String, Vec<SourceRef>) {
    let mut sources = Vec::new();
    let mut excerpts = String::new();
    for (i, h) in hits.iter().enumerate() {
        sources.push(SourceRef {
            conversation_id: h.conversation_id,
            session_id: h.session_id,
            project_name: h.project_name.clone(),
            snippet: h.snippet.clone(),
            message_id: cited_message(h),
        });
        excerpts.push_str(&format!(
            "[{}] ({} | {}) {}\n",
            i + 1,
            h.project_name.as_deref().unwrap_or("unknown"),
            h.role,
            h.snippet
        ));
    }
    (excerpts, sources)
}

/// Fail-soft listing when generation fails or no hits exist.
fn fail_soft_listing(sources: &[SourceRef], model_label: &str, err: Option<&str>) -> AskAnswer {
    let mut listing =
        String::from("Generation unavailable — returning retrieved excerpts only.\n\n");
    for (i, s) in sources.iter().enumerate() {
        listing.push_str(&format!(
            "[{}] ({}) {}\n\n",
            i + 1,
            s.project_name.as_deref().unwrap_or("unknown"),
            s.snippet
        ));
    }
    if let Some(e) = err {
        listing.push_str(&format!("(model error: {e})"));
    }
    AskAnswer {
        question: String::new(),
        answer: listing,
        model: format!("{model_label} (failed)"),
        local: false,
        cited: false,
        sources: sources.to_vec(),
        semantic_skipped: None,
        generation_error: Some(err.unwrap_or("no answer").to_string()),
    }
}

/// The system prompt of an answer from memory excerpts.
pub const ANSWER_SYSTEM: &str = "You answer from local memory excerpts. Cite [n] for each claim.";

/// The answer request around `excerpts`.
pub fn answer_prompt(question: &str, excerpts: &str) -> String {
    format!(
        "Answer using ONLY the excerpts. Cite sources as [n]. If the excerpts do not contain the answer, say so.\n\nQuestion: {question}\n\nExcerpts:\n{excerpts}"
    )
}

/// Answer `question` from the corpus; with `project`, only from that
/// project's messages and notes.
pub fn ask<C: GenericClient>(
    client: &mut C,
    actor: &Actor,
    question: &str,
    backend: &GenerationBackend,
    limit: i32,
    project: Option<&str>,
) -> Result<AskAnswer> {
    llm::ensure_local_or_allowed(backend)?;
    ask_with(client, actor, question, backend, limit, project, |prompt| {
        llm::complete(backend, Some(ANSWER_SYSTEM), prompt)
    })
}

/// [`ask`] with the model call passed in: the prompt holds only excerpts
/// of what `actor` may see.
pub(crate) fn ask_with<C: GenericClient>(
    client: &mut C,
    actor: &Actor,
    question: &str,
    backend: &GenerationBackend,
    limit: i32,
    project: Option<&str>,
    generate: impl FnOnce(&str) -> Result<String>,
) -> Result<AskAnswer> {
    // Hybrid retrieval: semantic (when embeddings exist) + lexical + memory/instructions.
    // Pure lexical `search_from` misses natural-language questions (whole-string ILIKE).
    let (embed, mut semantic_skipped) = match crate::embedding::resolve() {
        Ok(b) => (Some(b), None),
        Err(e) => (None, Some(format!("no embedding backend: {e:#}"))),
    };
    let (hits, failed) =
        search::hybrid_in_checked(client, actor, embed.as_ref(), question, limit, project)?;
    if let Some(e) = failed {
        eprintln!("search: semantic skipped: {e}");
        semantic_skipped = Some(format!("{e:#}"));
    }
    let (excerpts, sources) = build_excerpts(&hits);

    if sources.is_empty() {
        return Ok(AskAnswer {
            question: question.to_string(),
            answer: "No relevant records found in the corpus. Try a different query, or run ingest first.".into(),
            model: backend.label.clone(),
            local: llm::is_local(backend),
            cited: false,
            sources: vec![],
            semantic_skipped,
            generation_error: None,
        });
    }

    let prompt = answer_prompt(question, &excerpts);
    match generate(&prompt) {
        Ok(answer) => {
            // Trim and clean the answer; ensure it cites at least one source.
            let clean = answer.trim().to_string();
            let has_citation = clean.contains('[') && clean.contains(']');
            Ok(AskAnswer {
                question: question.to_string(),
                answer: clean,
                model: backend.label.clone(),
                local: llm::is_local(backend),
                cited: has_citation,
                sources,
                semantic_skipped,
                generation_error: None,
            })
        }
        Err(e) => {
            // Generation can fail (remote model, rate limit). The retrieval
            // path is still useful — return unverified sources rather than 500.
            let mut fallback = fail_soft_listing(&sources, &backend.label, Some(&e.to_string()));
            fallback.question = question.to_string();
            fallback.local = llm::is_local(backend);
            fallback.semantic_skipped = semantic_skipped;
            Ok(fallback)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_excerpts_labels_sources() {
        let hits = vec![
            SearchHit {
                message_id: Some(1),
                conversation_id: 10,
                session_id: uuid::Uuid::nil(),
                project_name: Some("proj".into()),
                source_tool: Some("claude".into()),
                role: "user".into(),
                snippet: "we chose postgres".into(),
                created_at: chrono::Utc::now(),
                score: 0.9,
                kind: "memory",
            },
            SearchHit {
                message_id: Some(2),
                conversation_id: 11,
                session_id: uuid::Uuid::nil(),
                project_name: None,
                source_tool: None,
                role: "memory".into(),
                snippet: "prefer sqlx".into(),
                created_at: chrono::Utc::now(),
                score: 0.8,
                kind: "memory",
            },
        ];
        let (excerpts, sources) = build_excerpts(&hits);
        assert_eq!(sources.len(), 2);
        assert!(excerpts.contains("[1]"));
        assert!(excerpts.contains("[2]"));
        assert!(excerpts.contains("we chose postgres"));
        // Memory hits carry a note id, not a message: no jump target.
        assert!(sources.iter().all(|s| s.message_id.is_none()));
    }

    #[test]
    fn message_hits_name_the_cited_message() {
        let hit = |kind: &'static str, id: i64| SearchHit {
            message_id: Some(id),
            conversation_id: 10,
            session_id: uuid::Uuid::nil(),
            project_name: None,
            source_tool: None,
            role: "assistant".into(),
            snippet: "s".into(),
            created_at: chrono::Utc::now(),
            score: 0.5,
            kind,
        };
        let (_, sources) = build_excerpts(&[
            hit("lexical", 7),
            hit("semantic", 8),
            hit("instruction", 9),
            hit("config", 10),
        ]);
        let ids: Vec<_> = sources.iter().map(|s| s.message_id).collect();
        assert_eq!(ids, vec![Some(7), Some(8), None, None]);
        let json = serde_json::to_value(&sources[2]).unwrap();
        assert!(json.get("message_id").is_none(), "absent, not null");
    }

    #[test]
    fn fail_soft_listing_shows_all_sources() {
        let sources = vec![
            SourceRef {
                conversation_id: 1,
                session_id: uuid::Uuid::nil(),
                project_name: Some("p".into()),
                snippet: "first".into(),
                message_id: Some(5),
            },
            SourceRef {
                conversation_id: 2,
                session_id: uuid::Uuid::nil(),
                project_name: None,
                snippet: "second".into(),
                message_id: None,
            },
        ];
        let a = fail_soft_listing(&sources, "gpt-4", Some("rate limit"));
        assert!(!a.cited);
        assert!(a.answer.contains("[1]"));
        assert!(a.answer.contains("[2]"));
        assert!(a.answer.contains("rate limit"));
        assert_eq!(a.sources.len(), 2);
    }

    #[test]
    fn ask_refuses_a_non_local_backend_before_anything_else() {
        use postgres::NoTls;
        let host = std::env::var("PGHOST").unwrap_or_else(|_| "localhost".into());
        let user = std::env::var("PGUSER")
            .unwrap_or_else(|_| std::env::var("USERNAME").unwrap_or_else(|_| "postgres".into()));
        let dbname = std::env::var("PGDATABASE").unwrap_or_else(|_| "throughline".into());
        let mut cfg = postgres::Config::new();
        cfg.host(&host)
            .port(
                std::env::var("PGPORT")
                    .ok()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(5432),
            )
            .user(&user)
            .dbname(&dbname);
        if let Ok(pw) = std::env::var("PGPASSWORD") {
            cfg.password(&pw);
        }
        let Ok(mut client) = cfg.connect(NoTls) else {
            eprintln!("skipping ask_refuses_a_non_local_backend_before_anything_else: no PostgreSQL reachable");
            return;
        };
        let backend = GenerationBackend {
            kind: llm::BackendKind::OpenAiCompatible,
            label: "compatible/m".into(),
            base_url: "https://api.example.com/v1".into(),
            model: "m".into(),
            api_key: None,
        };
        let err = ask(&mut client, &Actor::local(), "q", &backend, 5, None).unwrap_err();
        assert!(
            err.to_string().contains("THROUGHLINE_ALLOW_REMOTE_LLM"),
            "{err}"
        );
    }

    #[test]
    fn ask_sources_hide() {
        use crate::access::team_test::{assert_hidden, note, two_accounts};
        let Some(mut client) = crate::config::DbConfig::from_env().connect().ok() else {
            eprintln!("skipping ask_sources_hide: no PostgreSQL reachable");
            return;
        };
        let mut tx = client.transaction().expect("begin test tx");
        let (a, b) = two_accounts(&mut tx);
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let secret = format!("secret-{tag}");
        note(
            &mut tx,
            a.user_id,
            "private",
            &format!("plan {tag} {secret}"),
            "decision",
            None,
        );
        note(
            &mut tx,
            None,
            "shared",
            &format!("plan {tag} shared"),
            "decision",
            None,
        );
        // The model is a closure that keeps the prompt it was given.
        let backend = GenerationBackend {
            kind: llm::BackendKind::Ollama,
            label: "fake".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "fake".into(),
            api_key: None,
        };
        let mut asked = |actor: &Actor| {
            let mut prompt = String::new();
            let answer = ask_with(&mut tx, actor, &tag, &backend, 12, None, |p| {
                prompt = p.to_string();
                Ok("from [1]".into())
            })
            .expect("ask");
            (prompt, answer)
        };
        let (prompt, _) = asked(&a);
        assert!(prompt.contains(&secret), "A's own note reaches her prompt");
        let (prompt, answer) = asked(&b);
        assert_hidden(&prompt, &secret, "the prompt");
        assert_hidden(&format!("{:?}", answer.sources), &secret, "the sources");
        assert!(prompt.contains(&format!("plan {tag} shared")), "{prompt}");
    }

    /// An embedding model that answers a vector of the wrong size: ask still
    /// answers from the lexical hits and says why the semantic half was skipped.
    #[test]
    fn ask_falls_back_to_lexical_on_a_bad_vector() {
        let Some(mut client) = crate::config::DbConfig::from_env().connect().ok() else {
            eprintln!("skipping ask_falls_back_to_lexical_on_a_bad_vector: no PostgreSQL");
            return;
        };
        let mut tx = client.transaction().expect("begin test tx");
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let conv: i64 = tx
            .query_one(
                "INSERT INTO conversations (session_id, project_path, started_at) \
                 VALUES ($1, $2, now()) RETURNING id",
                &[&uuid::Uuid::new_v4(), &format!("p-{tag}")],
            )
            .unwrap()
            .get(0);
        tx.execute(
            "INSERT INTO messages (conversation_id, role, content, created_at) \
             VALUES ($1, 'user', $2, now())",
            &[&conv, &format!("rollout {tag} checklist")],
        )
        .unwrap();
        let backend = GenerationBackend {
            kind: llm::BackendKind::Ollama,
            label: "fake".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "fake".into(),
            api_key: None,
        };
        let mut prompt = String::new();
        let answer = crate::recall::test_ollama::answering(vec![0.5f32; 3], || {
            ask_with(&mut tx, &Actor::local(), &tag, &backend, 12, None, |p| {
                prompt = p.to_string();
                Ok("from [1]".into())
            })
        })
        .expect("ask answers");
        let skipped = answer.semantic_skipped.expect("the reason is kept");
        assert!(skipped.contains("unusable question vector"), "{skipped}");
        assert!(
            prompt.contains(&format!("rollout {tag} checklist")),
            "{prompt}"
        );
        assert!(answer.cited);
    }

    #[test]
    fn ask_project_filter_limits_messages() {
        use crate::access::team_test::note;
        let Some(mut client) = crate::config::DbConfig::from_env().connect().ok() else {
            eprintln!("skipping ask_project_filter_limits_messages: no PostgreSQL reachable");
            return;
        };
        let mut tx = client.transaction().expect("begin test tx");
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let model = format!("test-embed-{tag}");
        let mut v = vec![0.0f32; 768];
        v[0] = 1.0;
        let vector = crate::generate_embeddings::vector_literal(&v);
        let mine = format!("mine-{tag}");
        let other = format!("other-{tag}");
        let mut message = std::collections::HashMap::new();
        for project in [&mine, &other] {
            let conv: i64 = tx
                .query_one(
                    "INSERT INTO conversations (session_id, project_path, started_at) \
                     VALUES ($1, $2, now()) RETURNING id",
                    &[&uuid::Uuid::new_v4(), project],
                )
                .unwrap()
                .get(0);
            let id: i64 = tx
                .query_one(
                    "INSERT INTO messages (conversation_id, role, content, created_at) \
                     VALUES ($1, 'user', $2, now()) RETURNING id",
                    &[&conv, &format!("{tag} turn of {project}")],
                )
                .unwrap()
                .get(0);
            tx.execute(
                "INSERT INTO embeddings (source_type, source_id, model, embedding_768) \
                 VALUES ('message', $1, $2, $3::text::vector)",
                &[&id, &model, &vector],
            )
            .unwrap();
            note(
                &mut tx,
                None,
                "shared",
                &format!("{tag} note of {project}"),
                "decision",
                Some(project),
            );
            message.insert(project.clone(), id);
        }
        let backend = GenerationBackend {
            kind: llm::BackendKind::Ollama,
            label: "fake".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "fake".into(),
            api_key: None,
        };
        let mut asked = |project: Option<&str>| {
            let mut prompt = String::new();
            let answer = ask_with(&mut tx, &Actor::local(), &tag, &backend, 12, project, |p| {
                prompt = p.to_string();
                Ok("from [1]".into())
            })
            .expect("ask");
            (prompt, answer)
        };
        // Unfiltered, both projects' turns and notes reach the prompt.
        let (prompt, _) = asked(None);
        assert!(prompt.contains(&format!("turn of {other}")), "{prompt}");
        // With a project, only its own.
        let (prompt, answer) = asked(Some(&mine));
        assert!(prompt.contains(&format!("turn of {mine}")), "{prompt}");
        assert!(prompt.contains(&format!("note of {mine}")), "{prompt}");
        assert!(!prompt.contains(&other), "{prompt}");
        assert!(!answer.sources.is_empty());
        assert!(
            answer
                .sources
                .iter()
                .all(|s| s.project_name.as_deref() == Some(mine.as_str())),
            "{:?}",
            answer.sources
        );
        // The vector half: both messages are equally near, only the project's comes back.
        let near = search::nearest_messages(&mut tx, "embedding_768", &model, &v, &mine, 10)
            .expect("nearest");
        assert_eq!(
            near.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![message[&mine]]
        );
    }
}
