//! Does a memory survive being saved and come back on a search?
//!
//! The migration off Claude Code's auto-memory rests on this: 37 markdown files
//! go in through `memory_save`, and `memory_search` has to find them again in a
//! store that outlives the process. Everything else about the feature was built
//! and switched off, so the round trip had never been exercised end to end.

use std::sync::Arc;

use headroom_proxy::memory::backend::{MemoryBackend, MemorySearchResult};
use headroom_proxy::memory::ctx_backend::CtxMemoryBackend;
use headroom_proxy::memory::handler::{MemoryConfig, MemoryHandler, MemoryMode};
use headroom_proxy::memory::models::Memory;
use headroom_proxy::memory::tool_adapter::Provider;
use serde_json::json;

/// A handler on a real FTS5 store in `dir`, as `proxy.rs` builds it.
fn handler(dir: &std::path::Path) -> MemoryHandler {
    let mut handler = MemoryHandler::new(
        MemoryConfig {
            enabled: true,
            backend_name: "local".to_string(),
            inject_tools: true,
            mode: MemoryMode::Tool,
            top_k: 5,
            ..Default::default()
        },
        "test",
    );
    handler.set_backend(Arc::new(
        CtxMemoryBackend::open(dir).expect("open the FTS store"),
    ));
    handler
}

/// Drive one tool call the way a real turn does: hand the handler an assistant
/// response carrying the `tool_use`, and read back what it answers with.
/// [`call`] under an explicit partition key, the way the proxy drives it.
async fn call_as(
    handler: &MemoryHandler,
    user_id: &str,
    tool: &str,
    input: serde_json::Value,
) -> String {
    let response = json!({
        "content": [{"type": "tool_use", "id": "t1", "name": tool, "input": input}]
    });
    let results = handler
        .handle_memory_tool_calls(&response, user_id, Provider::Anthropic, None)
        .await;
    serde_json::to_string(&results).unwrap()
}

async fn call(handler: &MemoryHandler, tool: &str, input: serde_json::Value) -> String {
    let response = json!({
        "content": [{"type": "tool_use", "id": "t1", "name": tool, "input": input}]
    });
    assert!(
        handler.has_memory_tool_calls(&response, Provider::Anthropic),
        "the handler must recognise {tool} as its own"
    );
    let results = handler
        .handle_memory_tool_calls(&response, "default", Provider::Anthropic, None)
        .await;
    serde_json::to_string(&results).unwrap()
}

#[tokio::test]
async fn a_saved_memory_comes_back_on_a_search() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    call(
        &handler,
        "memory_save",
        json!({
            "content": "The split cache TTL cost +511% creation on live traffic and was reverted.",
            "title": "split ttl reverted",
        }),
    )
    .await;

    let found = call(
        &handler,
        "memory_search",
        json!({"query": "split cache TTL"}),
    )
    .await;

    assert!(
        found.contains("511%"),
        "a saved memory must be findable; got: {found}"
    );
}

#[tokio::test]
async fn a_memory_outlives_the_process_that_wrote_it() {
    let dir = tempfile::tempdir().unwrap();

    {
        let handler = handler(dir.path());
        call(
            &handler,
            "memory_save",
            json!({"content": "Relocation was 64% of the bill.", "title": "relocation"}),
        )
        .await;
    }

    // A second handler over the same directory, standing in for a restart.
    let reopened = handler(dir.path());
    let found = call(&reopened, "memory_search", json!({"query": "relocation"})).await;

    assert!(
        found.contains("64%"),
        "the store must survive a restart; got: {found}"
    );
}

/// One store is shared by every session and account, so saves collide.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_saves_all_land() {
    let dir = tempfile::tempdir().unwrap();
    let handler = Arc::new(handler(dir.path()));

    // Distinct subjects on purpose: `execute_save` deletes near-duplicates at
    // 0.92 similarity in the background, so near-identical fixtures would
    // measure the deduper rather than the concurrency.
    let subjects = [
        "the split cache TTL cost 511 percent more creation and was reverted",
        "images are billed by pixel dimensions, never by payload bytes",
        "relocation put blocks past the breakpoint and was 64 percent of the bill",
        "rust-analyzer was a rustup shim with no component installed behind it",
        "the tools array changes invalidate every live conversation at once",
        "offload digests Read results once they are four messages into history",
        "BM25 has no answer to an empty query, so listing needs enumeration",
        "Codex turns record no client bytes and skewed the savings metric",
        "context editing clears tool uses server side and is not billed",
        "the statusline fourth number is Anthropic's own window utilisation",
        "prefix divergence predicts cost better than the decline reason does",
        "subscription auth makes the Phase E normalizers passthrough entirely",
    ];
    let mut tasks = Vec::new();
    for (i, subject) in subjects.iter().enumerate() {
        let handler = Arc::clone(&handler);
        let subject = subject.to_string();
        tasks.push(tokio::spawn(async move {
            call(
                &handler,
                "memory_save",
                json!({"content": subject, "title": format!("m{i}")}),
            )
            .await
        }));
    }
    for task in tasks {
        let answer = task.await.expect("a save must not panic");
        assert!(
            answer.contains("saved"),
            "a concurrent save did not succeed: {answer}"
        );
    }

    let listed = call(&handler, "memory_list", json!({"limit": 100})).await;
    let landed = subjects.iter().filter(|s| listed.contains(*s)).count();

    assert_eq!(
        landed,
        subjects.len(),
        "every concurrent save must be readable back; got {listed}"
    );
}

/// Saving a restatement updates the original instead of adding a second row.
///
/// Nothing is deleted to achieve that — the duplicate simply never becomes a
/// row, and the caller is told which memory it landed on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_near_duplicate_merges_into_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    let first = call(
        &handler,
        "memory_save",
        json!({"content": "images are billed by pixel dimensions, not bytes"}),
    )
    .await;
    let second = call(
        &handler,
        "memory_save",
        json!({"content": "images are billed by pixel dimensions, not bytes."}),
    )
    .await;

    assert!(
        second.contains("merged"),
        "a restatement must merge: {second}"
    );
    assert!(
        second.contains("memory_update"),
        "and must say how to change it further: {second}"
    );

    let listed = call(&handler, "memory_list", json!({"limit": 100})).await;
    assert_eq!(
        listed.matches("pixel dimensions").count(),
        1,
        "one fact, one memory; got {listed}"
    );
    assert!(
        !first.contains("merged"),
        "the first save had nothing to merge into"
    );
}

/// Two facts that merely share vocabulary must stay two facts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn related_but_distinct_memories_are_both_kept() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    call(
        &handler,
        "memory_save",
        json!({"content":
        "the split cache TTL cost 511 percent more creation on live traffic and was reverted"}),
    )
    .await;
    call(
        &handler,
        "memory_save",
        json!({"content":
        "the reminder guard cut depth-standardised cache creation by 55 percent on live traffic"}),
    )
    .await;

    let listed = call(&handler, "memory_list", json!({"limit": 100})).await;
    assert!(listed.contains("511 percent"), "first fact lost: {listed}");
    assert!(listed.contains("55 percent"), "second fact lost: {listed}");
}

/// Distinct subjects, because a restatement now merges rather than duplicating.
const SUBJECTS_A: [&str; 4] = [
    "the reminder guard halved depth-standardised cache creation",
    "Gemini turns take a translated route with no client bytes recorded",
    "the parity harness replays captured bodies against the python port",
    "kompress is an ONNX model on disk that has never been switched on",
];
const SUBJECTS_B: [&str; 4] = [
    "prefix divergence predicts waste better than the decline reason",
    "tool membership rather than ordering splits the cached tools block",
    "proactive expansion pasted offloaded content back into the prompt",
    "the capture-beta capture run baseline must be beaten to ship",
];

/// Two handles on one directory, standing in for two proxy processes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_stores_over_one_directory_do_not_block_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let first = Arc::new(handler(dir.path()));
    let second = Arc::new(handler(dir.path()));

    let a = {
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            for (i, subject) in SUBJECTS_A.iter().enumerate() {
                call(
                    &first,
                    "memory_save",
                    json!({"content": subject, "title": format!("a{i}")}),
                )
                .await;
            }
        })
    };
    let b = {
        let second = Arc::clone(&second);
        tokio::spawn(async move {
            for (i, subject) in SUBJECTS_B.iter().enumerate() {
                call(
                    &second,
                    "memory_save",
                    json!({"content": subject, "title": format!("b{i}")}),
                )
                .await;
            }
        })
    };
    a.await.unwrap();
    b.await.unwrap();

    // Either handle must see both writers' memories.
    let listed = call(&second, "memory_list", json!({"limit": 100})).await;
    assert!(
        listed.contains(SUBJECTS_A[0]) && listed.contains(SUBJECTS_B[0]),
        "both processes' writes must be visible from either handle: {listed}"
    );
}

#[tokio::test]
async fn searching_an_empty_store_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    let found = call(&handler, "memory_search", json!({"query": "anything"})).await;

    assert!(
        !found.contains("error"),
        "an empty store should answer, not fail; got: {found}"
    );
}

#[tokio::test]
async fn a_listed_memory_is_the_one_that_was_saved() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    call(
        &handler,
        "memory_save",
        json!({"content": "Never mention AI in commits.", "title": "no ai attribution"}),
    )
    .await;

    let listed = call(&handler, "memory_list", json!({})).await;

    assert!(
        listed.contains("no ai attribution") || listed.contains("Never mention AI"),
        "list must show what was saved; got: {listed}"
    );
}

/// A restatement at a DIFFERENT scope must not be merged into.
///
/// Project search also reads the shared partition, so a `scope: "project"` save
/// that restates a global memory used to update the global row and report
/// "merged". The caller asked for a project memory, got none, and was told the
/// save had succeeded — observed 2026-08-26 on an acme-notifier fact that merged
/// at 86% overlap into a global record and stayed unfindable from the project.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restatement_at_another_scope_is_not_merged_into() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    // Production hands the handler an ALREADY-scoped user id; `scope: "global"`
    // then strips the project suffix off it. Both saves therefore run under one
    // session but land in two partitions, which is the case that broke.
    let scoped = "default::acme-notifier-9bd76697d7e95fae";
    let content = "the gitlab token lives in the acme-api env file, not in acme-notifier";
    let global = call_as(
        &handler,
        scoped,
        "memory_save",
        json!({"content": content, "scope": "global"}),
    )
    .await;
    assert!(
        !global.contains("merged"),
        "nothing to merge into: {global}"
    );

    let project = call_as(
        &handler,
        scoped,
        "memory_save",
        json!({"content": format!("{content}."), "scope": "project"}),
    )
    .await;

    assert!(
        !project.contains("\"merged\""),
        "a save must not merge across a scope boundary: {project}"
    );
    assert!(
        project.contains("saved"),
        "the project-scoped save must actually happen: {project}"
    );
    assert!(
        project.contains("scope_note"),
        "and must name the neighbour it declined to merge into: {project}"
    );
}

/// A fact about a sibling repository can be filed there from here.
///
/// Scope follows the session's cwd and a subagent inherits it, so before this
/// the only way to record an acme-notifier fact from an acme-api session was to
/// start a second session in the other directory. Observed 2026-08-26.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_project_files_the_memory_under_that_repository() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    // A real repository root, so `ProjectResolver` resolves it the way it
    // resolves a live session's cwd.
    let other = dir.path().join("sibling-repo");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::fs::write(other.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let here = "default::somewhere-else-0000000000000000";
    let saved = call_as(
        &handler,
        here,
        "memory_save",
        json!({"content": "the sibling ships only a yarn.lock, so npm ci fails",
               "project": other.display().to_string()}),
    )
    .await;
    assert!(saved.contains("saved"), "the save must land: {saved}");

    // Findable from the sibling, and absent from the session that wrote it.
    let from_sibling = call_as(
        &handler,
        &format!(
            "default::sibling-repo-{}",
            &sha256_hex(other.to_string_lossy().as_bytes())[..16]
        ),
        "memory_search",
        json!({"query": "yarn.lock npm ci"}),
    )
    .await;
    assert!(
        from_sibling.contains("yarn.lock"),
        "the sibling must find its own fact: {from_sibling}"
    );

    let from_here = call_as(
        &handler,
        here,
        "memory_search",
        json!({"query": "yarn.lock npm ci"}),
    )
    .await;
    assert!(
        !from_here.contains("yarn.lock"),
        "and the writing session must not keep it: {from_here}"
    );
}

/// Naming a project and asking for global at once is a contradiction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_and_a_global_scope_together_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    let out = call(
        &handler,
        "memory_save",
        json!({"content": "anything at all", "project": "/tmp", "scope": "global"}),
    )
    .await;
    assert!(
        out.contains("error"),
        "the contradiction must be refused: {out}"
    );
    assert!(out.contains("contradict"), "and must say why: {out}");
}

/// A blank `project` is not a request for one — it falls back to the session's
/// own scope rather than erroring.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blank_project_falls_back_to_the_session_scope() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    let out = call(
        &handler,
        "memory_save",
        json!({"content": "anything at all", "project": "   "}),
    )
    .await;
    // A blank path is no path: it falls back to the session's own scope.
    assert!(out.contains("saved"), "blank is not a request: {out}");
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn an_entity_filter_drops_the_memories_that_do_not_name_it() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    call(
        &handler,
        "memory_save",
        json!({
            "content": "Postgres on the analytics host keeps raw_payloads for 30 days.",
            "title": "postgres retention",
            "entities": ["postgres"],
        }),
    )
    .await;
    call(
        &handler,
        "memory_save",
        json!({
            "content": "Redis on the analytics host evicts the session cache under memory pressure.",
            "title": "redis eviction",
            "entities": ["redis"],
        }),
    )
    .await;

    let both = call(
        &handler,
        "memory_search",
        json!({"query": "analytics host"}),
    )
    .await;
    assert!(
        both.contains("raw_payloads") && both.contains("session cache"),
        "both memories must be reachable without a filter; got: {both}"
    );

    let narrowed = call(
        &handler,
        "memory_search",
        json!({"query": "analytics host", "entities": ["Redis"]}),
    )
    .await;
    assert!(
        narrowed.contains("session cache"),
        "the filter must keep the memory that names the entity; got: {narrowed}"
    );
    assert!(
        !narrowed.contains("raw_payloads"),
        "the filter must drop the memory that does not; got: {narrowed}"
    );
}

#[tokio::test]
async fn an_entity_filter_keeps_an_untagged_memory_that_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    // Saved without any entity tag at all. The model supplies those by hand and
    // frequently does not, so a filter that trusted the tag alone would lose
    // the one memory that answers the question.
    call(
        &handler,
        "memory_save",
        json!({
            "content": "Clickhouse rejects a nullable column in the sort key.",
            "title": "clickhouse sort key",
        }),
    )
    .await;

    let narrowed = call(
        &handler,
        "memory_search",
        json!({"query": "sort key", "entities": ["clickhouse"]}),
    )
    .await;
    assert!(
        narrowed.contains("nullable column"),
        "a memory that mentions the entity in its text must survive the filter; got: {narrowed}"
    );
}

/// Reads the live store. Ignored by default; run with `--ignored` after any
/// migration that rewrites records on disk.
#[tokio::test]
#[ignore]
async fn the_live_store_still_answers_a_search() {
    let dir = std::path::PathBuf::from(
        std::env::var("HOME").unwrap() + "/.claude-work/context-mode/memory",
    );
    if !dir.join("memories.db").exists() {
        eprintln!("no live store at {}; nothing to check", dir.display());
        return;
    }
    let handler = handler(&dir);

    let found = call_as(
        &handler,
        "default::headroom-19c7bd8b32ee09dd",
        "memory_search",
        json!({"query": "cache TTL", "top_k": 5}),
    )
    .await;
    eprintln!("live search: {found}");
    // The tool result nests the payload as an escaped string, so match on that.
    assert!(
        found.contains(r#"\"status\":\"found\""#),
        "the live store must still answer; got: {found}"
    );
}

#[tokio::test]
async fn a_project_path_that_does_not_exist_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());

    let out = call(
        &handler,
        "memory_save",
        json!({
            "content": "The staging warehouse keeps raw events for 14 days.",
            "title": "staging retention",
            "project": "~/definitely-not-a-repo-9f3a2b",
        }),
    )
    .await;

    assert!(
        !out.contains("saved"),
        "a mistyped project must not open a partition nobody will search: {out}"
    );
}

/// The JSON payload of the single tool result [`call_as`] returned.
fn payload(results: &str) -> serde_json::Value {
    let results: serde_json::Value = serde_json::from_str(results).unwrap();
    serde_json::from_str(results[0]["content"].as_str().unwrap()).unwrap()
}

/// Upstream `48df6df4`: `memory_update` and `memory_delete` take an id from the
/// model, and one store serves every user. An id that belongs to someone else
/// must read as unknown, not be overwritten or deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_users_memory_cannot_be_updated_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());
    let content = "alice deploys the billing service from the release branch only";
    let saved = call_as(
        &handler,
        "alice",
        "memory_save",
        json!({"content": content}),
    )
    .await;
    let id = payload(&saved)["memory_id"].as_str().unwrap().to_string();

    let deleted = call_as(&handler, "bob", "memory_delete", json!({"memory_id": id})).await;
    assert_eq!(payload(&deleted)["status"], "not_found", "{deleted}");
    let updated = call_as(
        &handler,
        "bob",
        "memory_update",
        json!({"memory_id": id, "new_content": "bob was here"}),
    )
    .await;
    assert_eq!(payload(&updated)["status"], "not_found", "{updated}");

    let listed = call_as(&handler, "alice", "memory_list", json!({})).await;
    assert!(
        listed.contains(&id) && listed.contains("release branch"),
        "alice's memory must be untouched: {listed}"
    );
    let bobs = call_as(&handler, "bob", "memory_list", json!({})).await;
    assert!(
        !bobs.contains("bob was here"),
        "a refused update must not save a replacement either: {bobs}"
    );
}

/// The control for the test above: the owner can still change their memory,
/// and so can a project session of the same user, whose search reads the
/// shared partition the memory lives in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_can_still_update_and_delete_their_own_memory() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());
    let saved = call_as(
        &handler,
        "alice",
        "memory_save",
        json!({"content": "alice prefers squash merges on the api repo"}),
    )
    .await;
    let id = payload(&saved)["memory_id"].as_str().unwrap().to_string();

    let updated = call_as(
        &handler,
        "alice",
        "memory_update",
        json!({"memory_id": id, "new_content": "alice prefers rebase merges on the api repo"}),
    )
    .await;
    assert_eq!(payload(&updated)["status"], "updated", "{updated}");

    let deleted = call_as(
        &handler,
        "alice::api-0000000000000000",
        "memory_delete",
        json!({"memory_id": id}),
    )
    .await;
    assert_eq!(payload(&deleted)["status"], "deleted", "{deleted}");
}

/// A project session of one user cannot see a sibling project's memory, so it
/// can neither update nor delete it: only its own partition and the shared
/// one are visible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sibling_projects_memory_cannot_be_updated_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let handler = handler(dir.path());
    let saved = call_as(
        &handler,
        "u1::b-0000000000000000",
        "memory_save",
        json!({"content": "project b pins the parser crate to the 0.4 series"}),
    )
    .await;
    let id = payload(&saved)["memory_id"].as_str().unwrap().to_string();

    let sibling = "u1::a-0000000000000000";
    let updated = call_as(
        &handler,
        sibling,
        "memory_update",
        json!({"memory_id": id, "new_content": "project a was here"}),
    )
    .await;
    assert_eq!(payload(&updated)["status"], "not_found", "{updated}");
    let deleted = call_as(&handler, sibling, "memory_delete", json!({"memory_id": id})).await;
    assert_eq!(payload(&deleted)["status"], "not_found", "{deleted}");

    let listed = call_as(&handler, "u1::b-0000000000000000", "memory_list", json!({})).await;
    assert!(
        listed.contains(&id) && listed.contains("0.4 series"),
        "project b's memory must be untouched: {listed}"
    );
}

/// A store whose `update_memory` always fails, so `memory_update` takes its
/// delete-and-save fallback.
struct FailingUpdate(Arc<CtxMemoryBackend>);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait::async_trait]
impl MemoryBackend for FailingUpdate {
    async fn save_memory(
        &self,
        content: &str,
        user_id: &str,
        importance: f64,
        facts: Option<&[String]>,
        entities: Option<&[String]>,
        extracted_entities: Option<&[serde_json::Value]>,
        relationships: Option<&[serde_json::Value]>,
        extracted_relationships: Option<&[serde_json::Value]>,
    ) -> Result<Memory, BoxError> {
        self.0
            .save_memory(
                content,
                user_id,
                importance,
                facts,
                entities,
                extracted_entities,
                relationships,
                extracted_relationships,
            )
            .await
    }
    async fn search_memories(
        &self,
        query: &str,
        user_id: &str,
        top_k: usize,
        include_related: bool,
    ) -> Result<Vec<MemorySearchResult>, BoxError> {
        self.0
            .search_memories(query, user_id, top_k, include_related)
            .await
    }
    async fn update_memory(
        &self,
        _memory_id: &str,
        _new_content: &str,
        _user_id: &str,
        _reason: Option<&str>,
    ) -> Result<Memory, BoxError> {
        Err("update unsupported".into())
    }
    async fn delete_memory(&self, memory_id: &str) -> Result<bool, BoxError> {
        self.0.delete_memory(memory_id).await
    }
    async fn get_memory(&self, memory_id: &str) -> Result<Option<Memory>, BoxError> {
        self.0.get_memory(memory_id).await
    }
    async fn clear_user(&self, user_id: &str) -> Result<usize, BoxError> {
        self.0.clear_user(user_id).await
    }
    async fn close(&self) -> Result<(), BoxError> {
        self.0.close().await
    }
}

/// When the store cannot update in place, the replacement keeps the original
/// memory's owner. A project session updating a shared memory must not move
/// it into the project's partition, where every other project stops seeing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_fallback_keeps_the_memory_in_its_owners_partition() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(CtxMemoryBackend::open(dir.path()).expect("open the FTS store"));
    let mut handler = handler(dir.path());
    handler.set_backend(Arc::new(FailingUpdate(Arc::clone(&store))));
    let shared = store
        .save_memory(
            "u1 prefers squash merges",
            "u1",
            0.5,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let updated = call_as(
        &handler,
        "u1::api-0000000000000000",
        "memory_update",
        json!({"memory_id": shared.id, "new_content": "u1 prefers rebase merges"}),
    )
    .await;
    let updated = payload(&updated);
    assert_eq!(updated["status"], "updated", "{updated}");
    assert_eq!(updated["note"], "Replaced via delete+save", "{updated}");
    let new_id = updated["memory_id"].as_str().unwrap();
    let replacement = store.get_memory(new_id).await.unwrap().unwrap();
    assert_eq!(replacement.content, "u1 prefers rebase merges");
    assert_eq!(
        replacement.user_id, "u1",
        "the shared memory must stay shared"
    );
}
