use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fabro_server::test_support::build_test_router;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::helpers::{api, response_json, test_app_state};

const RUN_A: &str = "01JNQVR7M0EJ5GKAT2SC4ERS1Z";
const RUN_B: &str = "01JNQVR7M0EJ5GKAT2SC4ERS20";

fn app() -> axum::Router {
    build_test_router(test_app_state())
}

fn json_request(method: Method, path: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(api(path))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(body).expect("work-item fixture should serialize"),
        ))
        .expect("work-item JSON request should build")
}

fn project_body() -> Value {
    json!({
        "displayName": "Fabro",
        "trackerProvider": "github",
        "trackerRepo": "denkhaus/work",
        // The run->project scope binding resolves through it
        // (denkhaus/work#991): a run on denkhaus/fabro maps here.
        "targetRepo": "denkhaus/fabro",
        "projectLabel": "project:fabro",
        "laneLabels": {"loop": "lane:loop"},
        "claimLabelPrefix": "fabro:run:",
        "claimCommentEnabled": false
    })
}

fn grant_body(item_key: &str, run_id: &str) -> Value {
    json!({"itemKey": item_key, "runId": run_id, "lane": "loop"})
}

async fn put_project(app: &axum::Router) {
    let response = app
        .clone()
        .oneshot(json_request(
            Method::PUT,
            "/projects/fabro",
            &project_body(),
        ))
        .await
        .expect("work-item test step should succeed");
    response_json(response, StatusCode::OK, "PUT /projects/fabro").await;
}

/// A close without evidence is refused at the boundary for EVERY
/// client (retro finding 2026-10-26: an empty close reason once landed
/// with nothing red): empty AND whitespace-only reasons both answer
/// 400 before any store or tracker call.
#[tokio::test]
async fn a_close_without_a_reason_is_refused_at_the_boundary() {
    let app = app();
    put_project(&app).await;

    for reason in ["", "   \n"] {
        let response = app
            .clone()
            .oneshot(json_request(
                Method::POST,
                "/projects/fabro/work-items/close",
                &json!({"itemKey": "denkhaus/work#1", "reason": reason}),
            ))
            .await
            .expect("close request should run");
        let value = response_json(
            response,
            StatusCode::BAD_REQUEST,
            "a reason-less close is refused",
        )
        .await;
        let detail = value["errors"][0]["detail"]
            .as_str()
            .expect("the error detail");
        assert!(
            detail.contains("close reason must not be empty"),
            "the refusal names the reason requirement: {detail}"
        );
    }
}

#[tokio::test]
async fn project_crud_and_the_claim_lifecycle() {
    let state = test_app_state();
    let app = build_test_router(state.clone());
    put_project(&app).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api("/projects/fabro"))
                .body(Body::empty())
                .expect("work-item test step should succeed"),
        )
        .await
        .expect("work-item test step should succeed");
    let project = response_json(response, StatusCode::OK, "GET /projects/fabro").await;
    assert_eq!(project["projectId"], "fabro");
    assert_eq!(project["trackerRepo"], "denkhaus/work");

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/projects/fabro/claims",
            &grant_body("denkhaus/work#1", RUN_A),
        ))
        .await
        .expect("work-item test step should succeed");
    let granted = response_json(response, StatusCode::OK, "POST /projects/fabro/claims").await;
    assert_eq!(granted["outcome"], "granted");
    assert_eq!(granted["claim"]["state"], "granted");
    let claim_id = granted["claim"]["claimId"]
        .as_str()
        .expect("claim id")
        .to_string();

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/projects/fabro/claims",
            &grant_body("denkhaus/work#1", RUN_B),
        ))
        .await
        .expect("work-item test step should succeed");
    let conflict = response_json(response, StatusCode::OK, "second grant").await;
    assert_eq!(conflict["outcome"], "conflict");
    assert_eq!(conflict["claim"]["runId"], RUN_A);

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "active"}),
        ))
        .await
        .expect("work-item test step should succeed");
    let active = response_json(response, StatusCode::OK, "activate claim").await;
    assert_eq!(active["state"], "active");

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "awaiting_merge", "prUrl": "https://github.com/o/r/pull/1"}),
        ))
        .await
        .expect("work-item test step should succeed");
    let awaiting = response_json(response, StatusCode::OK, "await merge").await;
    assert_eq!(awaiting["state"], "awaiting_merge");
    assert_eq!(awaiting["prUrl"], "https://github.com/o/r/pull/1");

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            &format!("/claims/{claim_id}/release"),
            &json!({"reason": "planner skipped"}),
        ))
        .await
        .expect("work-item test step should succeed");
    let released = response_json(response, StatusCode::OK, "release claim").await;
    assert_eq!(released["state"], "released");
    assert_eq!(released["releaseReason"], "planner skipped");

    // The prior claim released while its run's pull request still
    // awaits the merge verdict: the chain lock (denkhaus/work#2100,
    // ADR-0039 decision 5) refuses the re-grant — no second claim
    // while adjudication and merge are pending.
    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/projects/fabro/claims",
            &grant_body("denkhaus/work#1", RUN_B),
        ))
        .await
        .expect("work-item test step should succeed");
    let chain_locked = response_json(response, StatusCode::CONFLICT, "chain-locked re-grant").await;
    assert_eq!(
        chain_locked["errors"][0]["code"],
        "claim_prior_awaits_verdict"
    );
    assert!(
        chain_locked["errors"][0]["detail"]
            .as_str()
            .expect("the error detail")
            .contains("work#2100"),
        "the refusal names the chain lock: {}",
        chain_locked["errors"][0]["detail"]
    );

    // The adjudicator's refusal settles the chain: the re-grant frees.
    state
        .test_platform_records()
        .append(
            &RUN_A.parse::<fabro_types::RunId>().expect("run id parses"),
            &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                fabro_store::platform_records::RunOrchestrationRecord {
                    field:   fabro_types::OrchestrationField::Merge,
                    verdict: fabro_types::OrchestrationVerdict::Refused,
                    by_run:  None,
                },
            ),
            None,
        )
        .await
        .expect("verdict seed");

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/projects/fabro/claims",
            &grant_body("denkhaus/work#1", RUN_B),
        ))
        .await
        .expect("work-item test step should succeed");
    let regranted = response_json(response, StatusCode::OK, "re-grant").await;
    assert_eq!(regranted["outcome"], "granted");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api(&format!("/claims/{claim_id}/events")))
                .body(Body::empty())
                .expect("work-item test step should succeed"),
        )
        .await
        .expect("work-item test step should succeed");
    let events = response_json(response, StatusCode::OK, "claim events").await;
    let events = events["data"].as_array().expect("event list");
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["toState"], "granted");
    assert_eq!(events[1]["toState"], "active");
    assert_eq!(events[2]["toState"], "awaiting_merge");
    assert_eq!(events[3]["toState"], "released");
}

#[tokio::test]
async fn invalid_transition_returns_conflict() {
    let app = app();
    put_project(&app).await;
    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/projects/fabro/claims",
            &grant_body("denkhaus/work#2", RUN_A),
        ))
        .await
        .expect("work-item test step should succeed");
    let granted = response_json(response, StatusCode::OK, "grant").await;
    let claim_id = granted["claim"]["claimId"]
        .as_str()
        .expect("work-item test step should succeed");

    // A released claim is terminal: the pool never yields it again
    // (the granted→awaiting_merge arm is legal since denkhaus/work#2055
    // — the reconciler settles a never-activated claim of a completed
    // run — so the invalid pin moves to the terminal side).
    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "released"}),
        ))
        .await
        .expect("work-item test step should succeed");
    let _ = response_json(response, StatusCode::OK, "release").await;

    let response = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "awaiting_merge", "prUrl": "https://github.com/o/r/pull/2"}),
        ))
        .await
        .expect("work-item test step should succeed");
    let body = response_json(response, StatusCode::CONFLICT, "invalid transition").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("work-item test step should succeed")
            .contains("invalid work claim transition")
    );
}

#[tokio::test]
async fn missing_project_and_claim_return_not_found() {
    let app = app();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api("/projects/missing"))
                .body(Body::empty())
                .expect("work-item test step should succeed"),
        )
        .await
        .expect("work-item test step should succeed");
    response_json(response, StatusCode::NOT_FOUND, "missing project").await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api("/claims/00000000-0000-0000-0000-000000000000"))
                .body(Body::empty())
                .expect("work-item test step should succeed"),
        )
        .await
        .expect("work-item test step should succeed");
    response_json(response, StatusCode::NOT_FOUND, "missing claim").await;
}

#[tokio::test]
async fn invalid_project_id_is_rejected() {
    let app = app();
    let response = app
        .oneshot(json_request(
            Method::PUT,
            "/projects/Not_A_Project",
            &project_body(),
        ))
        .await
        .expect("work-item test step should succeed");
    response_json(response, StatusCode::BAD_REQUEST, "invalid project id").await;
}

#[tokio::test]
async fn the_reserved_self_project_id_is_refused() {
    let app = app();
    let response = app
        .oneshot(json_request(Method::PUT, "/projects/self", &project_body()))
        .await
        .expect("work-item test step should succeed");
    response_json(response, StatusCode::BAD_REQUEST, "reserved self").await;
}

mod next_item {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use chrono::Utc;
    use fabro_server::test_support::{TestAppStateBuilder, build_test_router};
    use fabro_work::{
        TrackerProvider, WorkItem, WorkItemComment, WorkItemDraft, WorkItemFilter, WorkProject,
    };
    use serde_json::{Value, json};
    use tokio::sync::Mutex as AsyncMutex;
    use tower::ServiceExt;

    use crate::helpers::{api, response_json};

    const RUN_A: &str = "01JNQVR7M0EJ5GKAT2SC4ERS1Z";
    const RUN_B: &str = "01JNQVR7M0EJ5GKAT2SC4ERS20";

    /// A scripted tracker: fixed items, recorded claim projections and
    /// the filters every list call received.
    struct FakeTracker {
        items:    Mutex<Vec<WorkItem>>,
        claims:   AsyncMutex<Vec<(String, String)>>,
        cleared:  AsyncMutex<Vec<(String, String)>>,
        filters:  AsyncMutex<Vec<WorkItemFilter>>,
        comments: Mutex<Vec<WorkItemComment>>,
        /// The comment write door's record (denkhaus/work#1753): every
        /// (item key, body) the `comment` write landed, in order.
        written:  AsyncMutex<Vec<(String, String)>>,
        /// Every item key a `get` read, in order — the read half of the
        /// refusal-before-any-tracker-call shapes (the relane door's
        /// LOCK WINS and blank-value gates answer before the tracker is
        /// touched at all).
        gets:     AsyncMutex<Vec<String>>,
    }

    impl FakeTracker {
        /// The filter's matches, untruncated and sorted the way the
        /// GitHub adapter sorts (priority, then updated_at) — the
        /// pipeline `list` pages and `list_with_total` also counts
        /// (denkhaus/work#1296).
        fn matching_items(&self, filter: &WorkItemFilter) -> Vec<WorkItem> {
            let mut items: Vec<WorkItem> = self
                .items
                .lock()
                .expect("work-item test step should succeed")
                .iter()
                .filter(|item| {
                    // The priority filter rides the prio: label, the
                    // adapters' composition (denkhaus/work#1665); the
                    // lane and raw-label filters stay recording-only in
                    // this fake (their tests assert the filter record).
                    let priority_ok = match filter.priority.as_deref() {
                        Some(priority) => item
                            .labels
                            .iter()
                            .any(|label| label == &format!("prio:{priority}")),
                        None => true,
                    };
                    match filter.query.as_deref() {
                        // Search mode mirrors the GitHub adapter: both states,
                        // case-insensitive title+body text match, relevance
                        // approximated by recency (the fake has no ranking
                        // signal).
                        Some(query) => {
                            let needle = query.trim().to_lowercase();
                            priority_ok
                                && (item.title.to_lowercase().contains(&needle)
                                    || item.body.to_lowercase().contains(&needle))
                        }
                        // List mode mirrors the open-only listing.
                        None => priority_ok && item.state == "open",
                    }
                })
                .cloned()
                .collect();
            items.sort_by_key(|item| (item.priority, item.updated_at));
            items
        }

        fn with_items(items: Vec<WorkItem>) -> Arc<Self> {
            Arc::new(Self {
                items:    Mutex::new(items),
                claims:   AsyncMutex::new(Vec::new()),
                cleared:  AsyncMutex::new(Vec::new()),
                filters:  AsyncMutex::new(Vec::new()),
                comments: Mutex::new(Vec::new()),
                written:  AsyncMutex::new(Vec::new()),
                gets:     AsyncMutex::new(Vec::new()),
            })
        }

        /// The comment-read fixture (ADR-0039 stage D part 2): the same
        /// scripted tracker with the comments every `list_comments` call
        /// answers — the port hands back whatever order it holds, the
        /// handler must not re-sort it.
        fn with_items_and_comments(
            items: Vec<WorkItem>,
            comments: Vec<WorkItemComment>,
        ) -> Arc<Self> {
            Arc::new(Self {
                items:    Mutex::new(items),
                claims:   AsyncMutex::new(Vec::new()),
                cleared:  AsyncMutex::new(Vec::new()),
                filters:  AsyncMutex::new(Vec::new()),
                comments: Mutex::new(comments),
                written:  AsyncMutex::new(Vec::new()),
                gets:     AsyncMutex::new(Vec::new()),
            })
        }
    }

    /// One fixture comment (the answer channel's two voices).
    fn comment(author: &str, body: &str) -> WorkItemComment {
        WorkItemComment {
            author:     author.to_string(),
            body:       body.to_string(),
            created_at: None,
            url:        None,
        }
    }

    fn item(number: u64, priority: i64) -> WorkItem {
        WorkItem {
            item_key: format!("denkhaus/work#{number}"),
            title: format!("Item {number}"),
            body: "the spec".to_string(),
            state: "open".to_string(),
            labels: vec!["project:fabro".to_string()],
            priority,
            url: format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: Some(Utc::now()),
            created_at: None,
            closed_at: None,
        }
    }

    #[async_trait]
    impl TrackerProvider for FakeTracker {
        // The counting read (denkhaus/work#1296): the fake mirrors the
        // GitHub adapter — the page is the filter's matches truncated
        // to `limit`, the total is the UNtruncated match count.
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            self.filters.lock().await.push(filter.clone());
            let mut items = self.matching_items(&filter);
            items.truncate(filter.limit.max(1));
            Ok(items)
        }

        async fn list_with_total(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<fabro_work::WorkItemPage> {
            self.filters.lock().await.push(filter.clone());
            let mut items = self.matching_items(&filter);
            let total = items.len() as u64;
            items.truncate(filter.limit.max(1));
            Ok(fabro_work::WorkItemPage {
                items,
                total: Some(total),
                view_fetched_at: None,
            })
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            self.gets.lock().await.push(item_key.to_string());
            Ok(self
                .items
                .lock()
                .expect("work-item test step should succeed")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            let number = items.len() as u64 + 1;
            let created = WorkItem {
                item_key:   format!("denkhaus/work#{number}"),
                title:      draft.title,
                body:       draft.body,
                state:      "open".to_string(),
                labels:     draft.labels,
                priority:   2,
                url:        format!("https://github.com/denkhaus/work/issues/{number}"),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at:  None,
            };
            items.push(created.clone());
            Ok(created)
        }

        async fn update(
            &self,
            _project: &WorkProject,
            item_key: &str,
            title: Option<&str>,
            body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            let entry = items
                .iter_mut()
                .find(|item| item.item_key == item_key)
                .ok_or_else(|| anyhow::anyhow!("work item {item_key} not found"))?;
            if let Some(title) = title {
                entry.title = title.to_string();
            }
            if let Some(body) = body {
                entry.body = body.to_string();
            }
            Ok(entry.clone())
        }

        async fn set_lane(
            &self,
            project: &WorkProject,
            item_key: &str,
            lane: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            let entry = items
                .iter_mut()
                .find(|item| item.item_key == item_key)
                .ok_or_else(|| anyhow::anyhow!("work item {item_key} not found"))?;
            // Mirrors the GitHub adapter: every declared lane label comes
            // off, then the new one goes on — a move never leaves two
            // lanes on one item.
            let declared: Vec<String> = project.lane_labels.values().cloned().collect();
            entry.labels.retain(|label| !declared.contains(label));
            if let Some(label) = lane.and_then(|lane| project.lane_labels.get(lane)) {
                entry.labels.push(label.clone());
            }
            Ok(entry.clone())
        }

        /// Mirrors the GitHub adapter: the `prio:p*` family comes off,
        /// then the new one goes on — a move never leaves two
        /// priorities on one item.
        async fn set_priority(
            &self,
            _project: &WorkProject,
            item_key: &str,
            priority: u8,
        ) -> anyhow::Result<WorkItem> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            let entry = items
                .iter_mut()
                .find(|item| item.item_key == item_key)
                .ok_or_else(|| anyhow::anyhow!("work item {item_key} not found"))?;
            entry.labels.retain(|label| !label.starts_with("prio:p"));
            entry.labels.push(format!("prio:p{priority}"));
            entry.priority = i64::from(priority);
            Ok(entry.clone())
        }

        /// The re-lane door's second half (denkhaus/work#2154): topic
        /// labels go on in place; an already-present label dedups.
        async fn add_labels(
            &self,
            _project: &WorkProject,
            item_key: &str,
            labels: &[String],
        ) -> anyhow::Result<WorkItem> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            let entry = items
                .iter_mut()
                .find(|item| item.item_key == item_key)
                .ok_or_else(|| anyhow::anyhow!("work item {item_key} not found"))?;
            for label in labels {
                if !entry.labels.contains(label) {
                    entry.labels.push(label.clone());
                }
            }
            Ok(entry.clone())
        }

        async fn close(
            &self,
            _project: &WorkProject,
            item_key: &str,
            reason: &str,
        ) -> anyhow::Result<()> {
            let mut items = self
                .items
                .lock()
                .expect("work-item test step should succeed");
            if let Some(entry) = items.iter_mut().find(|item| item.item_key == item_key) {
                entry.state = "closed".to_string();
                entry.body.push_str(reason);
            }
            Ok(())
        }

        /// The comment write record (denkhaus/work#1753): every body the
        /// write door landed, exactly as the tracker would receive it.
        async fn comment(
            &self,
            _project: &WorkProject,
            item_key: &str,
            body: &str,
        ) -> anyhow::Result<()> {
            self.written
                .lock()
                .await
                .push((item_key.to_string(), body.to_string()));
            Ok(())
        }

        /// The scripted comment read (ADR-0039 stage D part 2): the
        /// fixture's comments in their own order — the handler must pass
        /// them through untouched. Item existence is gated by `get`
        /// before this ever runs.
        async fn list_comments(
            &self,
            _project: &WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Vec<WorkItemComment>> {
            Ok(self
                .comments
                .lock()
                .expect("work-item test step should succeed")
                .clone())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            item_key: &str,
            run_id: &str,
        ) -> anyhow::Result<()> {
            self.claims
                .lock()
                .await
                .push((item_key.to_string(), run_id.to_string()));
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            item_key: &str,
            run_id: &str,
        ) -> anyhow::Result<()> {
            self.cleared
                .lock()
                .await
                .push((item_key.to_string(), run_id.to_string()));
            Ok(())
        }
    }

    async fn app_with_tracker(tracker: Arc<FakeTracker>) -> axum::Router {
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state);
        put_project(&app).await;
        app
    }

    async fn put_project(app: &axum::Router) {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    // The run->project scope binding resolves through it
                    // (denkhaus/work#991): a run on denkhaus/fabro maps here.
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn json_request(app: axum::Router, method: Method, path: &str, body: &Value) -> Value {
        let request = Request::builder()
            .method(method)
            .uri(api(path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("work-item test step should succeed"),
        )
        .expect("work-item test step should succeed")
    }

    #[tokio::test]
    async fn next_grants_the_highest_priority_free_item_and_projects_the_claim() {
        let tracker = FakeTracker::with_items(vec![item(2, 2), item(1, 1), item(3, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        // Both priority-1 items compete; the tracker's own order (priority,
        // then updated) picks item 1.
        assert_eq!(granted["outcome"], "granted");
        assert_eq!(granted["item"]["itemKey"], "denkhaus/work#1");
        assert_eq!(granted["claim"]["runId"], RUN_A);
        assert_eq!(granted["claim"]["state"], "granted");

        // The tracker projection happened (DB first, projection second).
        let claims = tracker.claims.lock().await;
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].0, "denkhaus/work#1");
        drop(claims);

        // A second run is routed to the NEXT free item, never the same one.
        let second = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_B, "lane": "loop"}),
        )
        .await;
        assert_eq!(second["outcome"], "granted");
        assert_eq!(second["item"]["itemKey"], "denkhaus/work#3");

        // The same run asking again is idempotent.
        let again = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        assert_eq!(again["outcome"], "already_held");
        assert_eq!(again["item"]["itemKey"], "denkhaus/work#1");
    }

    #[tokio::test]
    async fn next_skips_an_item_the_same_run_released_as_a_misroute() {
        // denkhaus/work#1179: a run that misroute-releases the lane head
        // must not be re-granted the same item on its next `/next` tick —
        // the head advances to the next landable candidate instead of
        // cycling, while another run stays free to claim the skipped item.
        let tracker = FakeTracker::with_items(vec![item(1, 1), item(2, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        assert_eq!(granted["outcome"], "granted");
        assert_eq!(granted["item"]["itemKey"], "denkhaus/work#1");
        let claim_id = granted["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();

        // The planner releases the misrouted claim and asks again.
        let released = json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/release"),
            &json!({"reason": "misroute"}),
        )
        .await;
        assert_eq!(released["state"], "released");

        let second = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        assert_eq!(second["outcome"], "granted");
        assert_eq!(
            second["item"]["itemKey"], "denkhaus/work#2",
            "the lane head advances past the run's own misroute release"
        );

        // The skip is per run: another run still gets the released item.
        let other = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_B, "lane": "loop"}),
        )
        .await;
        assert_eq!(other["outcome"], "granted");
        assert_eq!(other["item"]["itemKey"], "denkhaus/work#1");
    }

    #[tokio::test]
    async fn next_reports_empty_when_everything_is_claimed() {
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        assert_eq!(granted["outcome"], "granted");

        let empty = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_B, "lane": "loop"}),
        )
        .await;
        assert_eq!(empty["outcome"], "empty");
        assert!(empty["claim"].is_null());
    }

    #[tokio::test]
    async fn work_items_search_includes_closed_matches_and_plain_list_does_not() {
        let mut closed_match = item(7, 1);
        closed_match.state = "closed".to_string();
        closed_match.body = "the watchdog WARN threshold".to_string();
        let mut titled_match = item(9, 2);
        titled_match.title = "Watchdog tuning".to_string();
        let unrelated = item(10, 1);
        let tracker = FakeTracker::with_items(vec![closed_match, titled_match, unrelated]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?query=watchdog"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let searched = response_json(response, StatusCode::OK, "search mode").await;
        let keys = searched["data"]
            .as_array()
            .expect("search returns an array")
            .iter()
            .map(|item| item["itemKey"].as_str().expect("keys are strings"))
            .collect::<Vec<_>>();
        assert!(
            keys.contains(&"denkhaus/work#7"),
            "closed matches appear: {keys:?}"
        );
        assert!(
            keys.contains(&"denkhaus/work#9"),
            "open matches appear: {keys:?}"
        );
        assert!(
            !keys.contains(&"denkhaus/work#10"),
            "non-matching items stay out: {keys:?}"
        );
        assert_eq!(
            searched["total"].as_i64(),
            Some(2),
            "the pager's total is the tracker's exact match count (denkhaus/work#1296): {searched}"
        );
    }

    /// The label census seam (denkhaus/work#1001): `label` and `page`
    /// query params reach the tracker filter — `label` beside the
    /// project/lane labels, `page` as the 1-based results page.
    #[tokio::test]
    async fn label_and_page_query_params_reach_the_tracker_filter() {
        let tracker = FakeTracker::with_items(vec![item(1, 1), item(2, 2)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(
                        "/projects/fabro/work-items?label=arch&page=2&limit=100",
                    ))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        response_json(response, StatusCode::OK, "labeled paged list").await;

        let filters = tracker.filters.lock().await;
        assert_eq!(filters.len(), 1, "one list call reached the tracker");
        assert_eq!(filters[0].label.as_deref(), Some("arch"));
        assert_eq!(filters[0].page, 2);
        assert_eq!(filters[0].limit, 100);

        // The default stays page 1 with no label filter.
        drop(filters);
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        response_json(response, StatusCode::OK, "plain list").await;
        let filters = tracker.filters.lock().await;
        assert_eq!(filters[1].label, None);
        assert_eq!(filters[1].page, 1);
    }

    /// The census doors (work#1476): `state` reaches the tracker filter
    /// (`all` enumerated, the default open), the `cursor` names the page
    /// to serve, and the response carries `nextCursor` — a page filled
    /// to its size names the next token, anything shorter nulls it.
    #[tokio::test]
    async fn state_and_cursor_reach_the_filter_and_next_cursor_marks_the_walk() {
        let tracker = FakeTracker::with_items(vec![item(1, 1), item(2, 2)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        // The default: open enumeration, and a page short of its size
        // (2 matches against the default limit 50) is the LAST page.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let page = response_json(response, StatusCode::OK, "default list").await;
        assert!(
            page["nextCursor"].is_null(),
            "a short page is the last one: {page}"
        );

        // The cursor names the page (2), `state=all` reaches the
        // filter, and a page filled to its size (2 matches == limit 2)
        // names the next token (page 3).
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?state=all&cursor=2&limit=2"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let page = response_json(response, StatusCode::OK, "cursor walk").await;
        assert_eq!(
            page["nextCursor"].as_str(),
            Some("3"),
            "a full page names the next token: {page}"
        );
        let filters = tracker.filters.lock().await;
        assert_eq!(filters.len(), 2, "both lists reached the tracker");
        assert_eq!(
            filters[0].state,
            fabro_work::WorkItemStateFilter::Open,
            "the default enumerates open items"
        );
        assert_eq!(
            filters[1].state,
            fabro_work::WorkItemStateFilter::All,
            "state=all reaches the tracker"
        );
        assert_eq!(filters[1].page, 2, "the cursor names the page");
    }

    /// One tracker read per sorted page (denkhaus/work#1853): the door
    /// hands the sort to the tracker filter and reads exactly one page
    /// — the pre-#1853 door accumulated up to three tracker pages of
    /// 100 in memory and re-sorted them.
    #[tokio::test]
    async fn a_sorted_page_is_exactly_one_tracker_read() {
        let tracker = FakeTracker::with_items((1..=300).map(|n| item(n, 1)).collect());
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let page = json_request(
            app.clone(),
            Method::GET,
            "/projects/fabro/work-items?sort=title&direction=desc&page=3&limit=50",
            &json!(null),
        )
        .await;
        assert_eq!(page["data"].as_array().map(Vec::len), Some(50));
        let filters = tracker.filters.lock().await;
        assert_eq!(filters.len(), 1, "one read, no accumulation: {filters:?}");
        assert_eq!(filters[0].sort, Some(fabro_work::WorkItemSort::Title));
        assert_eq!(filters[0].direction, fabro_types::SortDirection::Desc);
        assert_eq!(filters[0].page, 3);
        assert_eq!(filters[0].limit, 50);
    }

    /// The priority door (denkhaus/work#1665): the `priority` query
    /// param reaches the tracker filter, and the prio: label
    /// containment answers `priority=p1` with only the item carrying
    /// the `prio:p1` label.
    #[tokio::test]
    async fn priority_filter_selects_the_items_carrying_the_prio_label() {
        let mut p1 = item(1, 1);
        p1.labels.push("prio:p1".to_string());
        let mut p2 = item(2, 2);
        p2.labels.push("prio:p2".to_string());
        let tracker = FakeTracker::with_items(vec![p1, p2]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?priority=p1"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let page = response_json(response, StatusCode::OK, "priority list").await;
        let keys = page["data"]
            .as_array()
            .expect("the list returns an array")
            .iter()
            .map(|item| item["itemKey"].as_str().expect("keys are strings"))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec!["denkhaus/work#1"],
            "only the p1-labeled item answers: {page}"
        );

        let filters = tracker.filters.lock().await;
        assert_eq!(
            filters[0].priority.as_deref(),
            Some("p1"),
            "the param reaches the tracker filter"
        );
    }

    /// work#2234: a p4 item is listable and filterable end to end —
    /// the read side carries the full p0-p4 family, the same set the
    /// write doors accept (a p4 item used to be settable but
    /// unfilterable).
    #[tokio::test]
    async fn a_p4_item_is_filterable_end_to_end() {
        let mut p4 = item(1, 1);
        p4.labels.push("prio:p4".to_string());
        let mut p1 = item(2, 2);
        p1.labels.push("prio:p1".to_string());
        let tracker = FakeTracker::with_items(vec![p4, p1]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?priority=p4"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let page = response_json(response, StatusCode::OK, "p4 priority list").await;
        let keys = page["data"]
            .as_array()
            .expect("the list returns an array")
            .iter()
            .map(|item| item["itemKey"].as_str().expect("keys are strings"))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec!["denkhaus/work#1"],
            "only the p4-labeled item answers: {page}"
        );

        let filters = tracker.filters.lock().await;
        assert_eq!(
            filters[0].priority.as_deref(),
            Some("p4"),
            "the p4 param reaches the tracker filter"
        );
    }

    /// The comment READ verb over HTTP (ADR-0039 stage D part 2,
    /// denkhaus/work#1107): the answer channel serves the provider's
    /// comments in CHRONOLOGICAL order untouched (the operator's answer
    /// must read after the parked question), and a missing item answers
    /// 404 before any comment read.
    #[tokio::test]
    async fn comments_read_in_provider_order_and_a_missing_item_is_not_found() {
        let tracker = FakeTracker::with_items_and_comments(vec![item(7, 1)], vec![
            comment(
                "adjudicator-bot",
                "parked-fork: residual file — unfinished or exempt?",
            ),
            comment("denkhaus", "exempt — the residual ships as-is"),
        ]);
        let app = app_with_tracker(tracker).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(
                        "/projects/fabro/work-items/denkhaus%2Fwork%237/comments",
                    ))
                    .body(Body::empty())
                    .expect("comment read request should build"),
            )
            .await
            .expect("comment read request should run");
        let body = response_json(response, StatusCode::OK, "comment read").await;
        let comments = body["comments"]
            .as_array()
            .expect("the response carries the comments array");
        assert_eq!(comments.len(), 2, "both fixture comments come back: {body}");
        assert_eq!(
            comments[0]["author"].as_str(),
            Some("adjudicator-bot"),
            "chronological order is preserved, oldest first: {body}"
        );
        assert!(
            comments[0]["body"]
                .as_str()
                .expect("the question body")
                .contains("parked-fork")
        );
        assert_eq!(comments[1]["author"].as_str(), Some("denkhaus"));
        assert!(
            comments[1]["body"]
                .as_str()
                .expect("the answer body")
                .contains("exempt"),
            "the operator's answer rides the channel: {body}"
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(
                        "/projects/fabro/work-items/denkhaus%2Fwork%2399/comments",
                    ))
                    .body(Body::empty())
                    .expect("comment read request should build"),
            )
            .await
            .expect("comment read request should run");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "an unknown item answers 404 before any comment read"
        );
    }

    /// The comment WRITE verb over HTTP (denkhaus/work#1753): the door
    /// lands the body on the tracker MANDATORILY provenance-marked — the
    /// server appends the `via fabro` block naming the acting principal,
    /// so the author is readable behind the forge account. A blank body
    /// is refused 400 and a missing item 404 before any write.
    #[tokio::test]
    async fn comment_write_lands_the_provenance_marked_body() {
        let tracker = FakeTracker::with_items(vec![item(7, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(
                        "/projects/fabro/work-items/denkhaus%2Fwork%237/comments",
                    ))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "body": "exempt — the residual ships as-is"
                        }))
                        .expect("comment write body should serialize"),
                    ))
                    .expect("comment write request should build"),
            )
            .await
            .expect("comment write request should run");
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "the write lands with no content"
        );

        let written = tracker.written.lock().await;
        assert_eq!(written.len(), 1, "exactly one comment landed: {written:?}");
        assert_eq!(written[0].0, "denkhaus/work#7");
        let body = &written[0].1;
        assert!(
            body.starts_with("exempt — the residual ships as-is"),
            "the prose rides first, untouched: {body}"
        );
        assert!(
            body.contains("\n\n---\nvia fabro user "),
            "the mandatory provenance block is server-stamped: {body}"
        );
        drop(written);

        // A blank body is refused with a teaching error before any write.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(
                        "/projects/fabro/work-items/denkhaus%2Fwork%237/comments",
                    ))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"body": "   "}))
                            .expect("blank body should serialize"),
                    ))
                    .expect("blank comment request should build"),
            )
            .await
            .expect("blank comment request should run");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A missing item answers 404 before any comment write.
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(
                        "/projects/fabro/work-items/denkhaus%2Fwork%2399/comments",
                    ))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"body": "an answer"}))
                            .expect("missing item body should serialize"),
                    ))
                    .expect("missing item request should build"),
            )
            .await
            .expect("missing item request should run");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let written = tracker.written.lock().await;
        assert_eq!(
            written.len(),
            1,
            "no refused call wrote a comment: {written:?}"
        );
    }

    #[tokio::test]
    async fn closing_an_item_releases_its_claim_and_clears_the_projection() {
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        let claim_id = granted["claim"]["claimId"]
            .as_str()
            .expect("work-item test step should succeed")
            .to_string();

        let closed = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#1", "reason": "landed"}),
        )
        .await;
        assert_eq!(closed["item"]["state"], "closed");
        assert_eq!(
            closed["overriddenRadius"].as_array().map_or(0, Vec::len),
            0,
            "an unforced close with an empty radius overrides nothing"
        );

        let claim =
            json_request(app, Method::GET, &format!("/claims/{claim_id}"), &json!({})).await;
        assert_eq!(claim["state"], "released");
        assert_eq!(claim["releaseReason"], "item closed");

        let cleared = tracker.cleared.lock().await;
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].0, "denkhaus/work#1");
    }

    /// The create door POSTs once and hands back the raw response, so a
    /// test can assert the STATUS (the refusal) and then the body.
    async fn post_create(app: &axum::Router, body: &Value) -> axum::response::Response {
        let request = Request::builder()
            .method(Method::POST)
            .uri(api("/projects/fabro/work-items"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("work-item fixture should serialize"),
            ))
            .expect("work-item test step should succeed");
        app.clone()
            .oneshot(request)
            .await
            .expect("work-item test step should succeed")
    }

    #[tokio::test]
    async fn creating_an_item_carries_the_project_label() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let created = json_request(
            app,
            Method::POST,
            "/projects/fabro/work-items",
            &json!({
                "title": "Revisor finding",
                "body": "the spec",
                "labels": ["revision", "prio:p1", "type:bug"]
            }),
        )
        .await;
        assert_eq!(created["itemKey"], "denkhaus/work#1");
        assert!(
            created["labels"]
                .as_array()
                .expect("work-item test step should succeed")
                .iter()
                .any(|label| label == "project:fabro")
        );
        assert!(
            created["labels"]
                .as_array()
                .expect("work-item test step should succeed")
                .iter()
                .any(|label| label == "revision")
        );
    }

    /// The lane choice on the create door (denkhaus/work#2154): an
    /// explicit `lane` is a declared lane NAME the server resolves to
    /// the lane's label — the tool passes the name and never derives the
    /// label itself.
    #[tokio::test]
    async fn a_create_with_an_explicit_lane_carries_that_lanes_label() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let created = json_request(
            app,
            Method::POST,
            "/projects/fabro/work-items",
            &json!({
                "title": "A laned filing",
                "body": "the spec",
                "lane": "loop",
                "labels": ["deferred", "prio:p2", "type:task"]
            }),
        )
        .await;
        let labels = created["labels"].as_array().expect("the label list");
        assert!(
            labels.contains(&json!("lane:loop")),
            "the explicit lane lands as the declared label: {labels:?}"
        );
        assert!(labels.contains(&json!("project:fabro")));
        assert!(labels.contains(&json!("deferred")));
    }

    /// The default is unchanged (denkhaus/work#2154): a create without
    /// `lane` adds NO lane label — the item lands in no lane, exactly as
    /// every pre-existing filing did.
    #[tokio::test]
    async fn a_create_without_a_lane_adds_no_lane_label() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let created = json_request(
            app,
            Method::POST,
            "/projects/fabro/work-items",
            &json!({
                "title": "An unlaned filing",
                "body": "the spec",
                "labels": ["deferred", "prio:p2", "type:task"]
            }),
        )
        .await;
        assert_eq!(created["itemKey"], "denkhaus/work#1");
        let labels = created["labels"].as_array().expect("the label list");
        assert!(
            !labels.iter().any(|label| {
                label
                    .as_str()
                    .is_some_and(|label| label.starts_with("lane:"))
            }),
            "no lane label is invented: {labels:?}"
        );
    }

    /// An unknown lane is refused 400 naming the declared lanes, and a
    /// raw lane: family entry contradicting `lane` is refused 400 — both
    /// BEFORE the tracker: no item row exists after either refusal.
    #[tokio::test]
    async fn an_unknown_or_contradicted_lane_is_refused_before_the_tracker() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;
        let filing = json!({"title": "Refused lane", "body": "the spec", "labels": ["prio:p2", "type:task"]});

        // `develop` is not declared by this project's fixture.
        let mut body = filing.clone();
        body["lane"] = json!("develop");
        let value = response_json(
            post_create(&app, &body).await,
            StatusCode::BAD_REQUEST,
            "an unknown lane is refused",
        )
        .await;
        let detail = value["errors"][0]["detail"].as_str().expect("the detail");
        assert!(
            detail.contains("develop"),
            "the refusal names the lane: {detail}"
        );
        assert!(
            detail.contains("loop"),
            "the refusal names the declared lanes: {detail}"
        );

        let mut body = filing;
        body["lane"] = json!("loop");
        body["labels"] = json!(["lane:develop", "prio:p2", "type:task"]);
        let value = response_json(
            post_create(&app, &body).await,
            StatusCode::BAD_REQUEST,
            "a contradicting raw lane label is refused",
        )
        .await;
        let detail = value["errors"][0]["detail"].as_str().expect("the detail");
        assert!(
            detail.contains("lane:develop"),
            "the refusal names the raw label: {detail}"
        );

        let items = tracker
            .items
            .lock()
            .expect("work-item test step should succeed");
        assert!(items.is_empty(), "the tracker stayed untouched: {items:?}");
    }

    /// The mandatory filing labels (work#2026): a create carrying one
    /// `prio:pN` and one `type:<t>` label passes — the shape the CLI
    /// (`--priority`/`--type` derive the labels) and the engine tool
    /// (its required parameters derive the labels into the array) both
    /// post once their mapping ran. One validation serves every door.
    #[tokio::test]
    async fn a_create_carrying_priority_and_type_labels_passes() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        // The CLI path: --priority 1 --type bug derive exactly these labels.
        let created = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items",
            &json!({
                "title": "A CLI filing",
                "body": "the spec",
                "labels": ["prio:p1", "type:bug"]
            }),
        )
        .await;
        assert_eq!(created["itemKey"], "denkhaus/work#1");

        // The engine-tool path: priority 0 + type epic map into the same
        // labels array (plus its extra labels) before the door.
        let created = json_request(
            app,
            Method::POST,
            "/projects/fabro/work-items",
            &json!({
                "title": "An engine-tool filing",
                "body": "the spec",
                "labels": ["lane:loop", "prio:p0", "type:epic"]
            }),
        )
        .await;
        assert_eq!(created["itemKey"], "denkhaus/work#2");
        let labels = created["labels"].as_array().expect("the label list");
        assert!(labels.contains(&json!("prio:p0")));
        assert!(labels.contains(&json!("type:epic")));
    }

    /// Missing priority is refused with the named 422 code, and the
    /// detail names the `prio` family (work#2026).
    #[tokio::test]
    async fn a_create_without_a_priority_label_is_refused_naming_prio() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = post_create(
            &app,
            &json!({
                "title": "No priority",
                "body": "the spec",
                "labels": ["type:bug"]
            }),
        )
        .await;
        let value = response_json(response, StatusCode::UNPROCESSABLE_ENTITY, "no prio").await;
        assert_eq!(
            value["errors"][0]["code"], "filing_missing_mandatory_labels",
            "the refusal carries the stable code: {value}"
        );
        let detail = value["errors"][0]["detail"].as_str().expect("the detail");
        assert!(detail.contains("prio"), "the refusal names prio: {detail}");
        assert!(
            !detail.contains("missing: type"),
            "type is not missing: {detail}"
        );
    }

    /// Missing type is refused with the named 422 code, and the detail
    /// names the `type` family (work#2026).
    #[tokio::test]
    async fn a_create_without_a_type_label_is_refused_naming_type() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = post_create(
            &app,
            &json!({
                "title": "No type",
                "body": "the spec",
                "labels": ["prio:p2"]
            }),
        )
        .await;
        let value = response_json(response, StatusCode::UNPROCESSABLE_ENTITY, "no type").await;
        assert_eq!(
            value["errors"][0]["code"], "filing_missing_mandatory_labels",
            "the refusal carries the stable code: {value}"
        );
        let detail = value["errors"][0]["detail"].as_str().expect("the detail");
        assert!(detail.contains("type"), "the refusal names type: {detail}");
        assert!(
            !detail.contains("missing: prio"),
            "prio is not missing: {detail}"
        );
    }

    /// A label-shaped family member that is NOT in the vocabulary does
    /// not satisfy the mandate (`prio:p12`, `type:story`), and a create
    /// missing BOTH families names both in the refusal.
    #[tokio::test]
    async fn out_of_vocabulary_family_labels_do_not_satisfy_the_mandate() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        for labels in [
            json!(["prio:p12", "type:story"]),
            json!(["prio:px", "type:"]),
            json!([]),
        ] {
            let response = post_create(
                &app,
                &json!({"title": "Neither family", "body": "the spec", "labels": labels}),
            )
            .await;
            let value = response_json(
                response,
                StatusCode::UNPROCESSABLE_ENTITY,
                "out-of-vocabulary families are refused",
            )
            .await;
            assert_eq!(
                value["errors"][0]["code"], "filing_missing_mandatory_labels",
                "the refusal carries the stable code: {value}"
            );
            let detail = value["errors"][0]["detail"].as_str().expect("the detail");
            assert!(
                detail.contains("missing: prio, type"),
                "both missing families are named: {detail}"
            );
        }
    }

    /// The refusal fires BEFORE the tracker: no item row exists after a
    /// refused create (the labels gate precedes the tracker create).
    #[tokio::test]
    async fn a_refused_create_never_reaches_the_tracker() {
        let tracker = FakeTracker::with_items(vec![]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let response = post_create(
            &app,
            &json!({"title": "Refused", "body": "the spec", "labels": []}),
        )
        .await;
        response_json(response, StatusCode::UNPROCESSABLE_ENTITY, "refused create").await;

        let items = tracker
            .items
            .lock()
            .expect("work-item test step should succeed");
        assert!(items.is_empty(), "the tracker stayed untouched: {items:?}");
    }

    #[tokio::test]
    async fn work_routes_accept_run_tools_workers_and_refuse_plain_workers() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };
        use tower::ServiceExt;

        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        // A real run on denkhaus/fabro: the work-route scope binds run ->
        // target repo -> project (denkhaus/work#991), and grant pins the
        // body runId to the authenticated run.
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let plain = state.test_issue_worker_token(&run_id);
        let refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/next"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {plain}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "runId": run_id.to_string(),
                            "lane": "loop"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "a plain run worker lacks the run-tools capability"
        );

        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let granted = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/next"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "runId": run_id.to_string(),
                            "lane": "loop"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = granted.status();
        let granted_text = String::from_utf8(
            axum::body::to_bytes(granted.into_body(), usize::MAX)
                .await
                .expect("body")
                .to_vec(),
        )
        .expect("utf-8 body");
        assert_eq!(
            status,
            StatusCode::OK,
            "next grant through the bound worker: {granted_text}"
        );
        let body: Value = serde_json::from_str(&granted_text).expect("json");
        assert_eq!(body["outcome"], "granted");
    }

    /// The bench-roundtrip registry (denkhaus/work#2023): a worker create
    /// from a BENCH-labeled run records its filing for the reconciler's
    /// sweep; a plain (unlabeled) production run files nothing into the
    /// registry — the create's own capability is unchanged either way.
    #[tokio::test]
    async fn a_worker_filing_from_a_bench_run_lands_in_the_roundtrip_registry() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target, test_store_bundle,
        };

        let tracker = FakeTracker::with_items(vec![]);
        // The store bundle is created HERE (not inside the builder) so the
        // fixture can stamp the bench label into the run summary store's
        // own database — the view tables live there, not on the platform
        // records pool (see the projector's two-pool wiring).
        let (store, artifact_store) = test_store_bundle();
        let state = TestAppStateBuilder::new()
            .store_bundle(Arc::clone(&store), artifact_store)
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        let bench_run = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let plain_run = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        // The bench-origin signal (work#1538): the workbench sets the
        // `bench=<id>` label at create; the fixture stamps it onto the
        // committed projection the door reads.
        stamp_bench_label(&store, &bench_run, "b-42").await;

        for run_id in [&bench_run, &plain_run] {
            let token = state.test_issue_worker_token_with_run_tools(run_id);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api("/projects/fabro/work-items"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "title": "Probe roundtrip item",
                                "body": "the probe roundtrip spec",
                                "labels": ["prio:p2", "type:task"]
                            }))
                            .expect("fixture serializes"),
                        ))
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::CREATED,
                "the worker create itself is unchanged: {run_id}"
            );
        }

        let work = fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
        let unswept = work
            .unswept_run_filed_items("fabro")
            .await
            .expect("registry read");
        assert_eq!(
            unswept
                .iter()
                .map(|row| (row.item_key.as_str(), row.run_id))
                .collect::<Vec<_>>(),
            vec![("denkhaus/work#1", bench_run)],
            "only the bench run's filing is registered for the sweep"
        );
    }

    /// The decision half of create-with-refs (denkhaus/work#2204): a
    /// worker filing through the create door writes its OWN audit block
    /// beside the link — `by_run` names the filing run, `decision` is
    /// `filed`, the reason names the item, and the clock is set: parity
    /// with a link_existing record's decision block.
    #[tokio::test]
    async fn a_worker_filing_with_observation_refs_writes_its_filed_decision_block() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target, test_store_bundle,
        };

        let tracker = FakeTracker::with_items(vec![]);
        let (store, artifact_store) = test_store_bundle();
        let state = TestAppStateBuilder::new()
            .store_bundle(Arc::clone(&store), artifact_store)
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        // The filing run owns the record it files (a triager files a
        // painpoint it read on another run; the worker's own record is
        // the minimal fixture of the same shape).
        let worker = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        store
            .run_summary_store()
            .platform_records()
            .append(
                &worker,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      "worker-filed painpoint".to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation record seed");
        let token = state.test_issue_worker_token_with_run_tools(&worker);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "title": "Worker filed decision item",
                            "body": "the finding, the run it came from, what closes it",
                            "labels": ["prio:p2", "type:bug"],
                            "observations": [{"runId": worker.to_string(), "seq": 1}],
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        let body = response_json(response, StatusCode::CREATED, "worker create with refs").await;

        // The decision row rode the create beside the link: the source
        // record carries the full audit block.
        let work = fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
        let decisions = work
            .decisions_for_run(&worker)
            .await
            .expect("decisions read");
        assert_eq!(decisions.len(), 1, "one decision per referenced record");
        let decision = &decisions[0];
        assert_eq!(decision.seq, 1, "the decision keys on the record's seq");
        assert_eq!(decision.decision, "filed", "the filing decision value");
        assert_eq!(
            decision.by_run,
            Some(worker),
            "the filing run is the deciding run: {decision:?}"
        );
        assert_eq!(
            decision.reason,
            format!(
                "filed as {}",
                body["itemKey"]
                    .as_str()
                    .expect("the create echoes its item key")
            ),
            "the reason names the filed item: {decision:?}"
        );
        let age_seconds = (chrono::Utc::now() - decision.decided_at).num_seconds();
        assert!(
            (0..300).contains(&age_seconds),
            "the decision's clock is set to the filing moment: {decision:?}"
        );
        let links = work
            .linked_observations_for_runs(&[worker])
            .await
            .expect("links read");
        assert_eq!(
            links.len(),
            1,
            "the link row landed beside the decision: {links:?}"
        );
    }

    /// Stamp the bench-origin label onto a run's committed projection
    /// (the fixture form of the workbench's create-time label). The view
    /// tables live on the run summary store's own database — the pool the
    /// projector's committed projection writes to.
    async fn stamp_bench_label(
        store: &Arc<fabro_store::Database>,
        run_id: &fabro_types::RunId,
        bench_id: &str,
    ) {
        let pool = store.run_summary_store().pool();
        let json: Option<String> =
            sqlx::query_scalar("SELECT projection_json FROM petri_projection WHERE run_id = ?")
                .bind(run_id.to_string())
                .fetch_optional(&pool)
                .await
                .expect("the projection read runs")
                .flatten();
        let json = json.expect("the run's projection row exists after the create settled");
        let mut projection: serde_json::Value =
            serde_json::from_str(&json).expect("projection json parses");
        projection["spec"]["labels"] = serde_json::json!({ "bench": bench_id });
        sqlx::query("UPDATE petri_projection SET projection_json = ? WHERE run_id = ?")
            .bind(serde_json::to_string(&projection).expect("projection re-serializes"))
            .bind(run_id.to_string())
            .execute(&pool)
            .await
            .expect("projection label stamp");
    }

    #[tokio::test]
    async fn updating_an_item_edits_title_and_body_in_place() {
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let updated = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/update",
            &json!({
                "itemKey": "denkhaus/work#1",
                "title": "Item 1 (corrected)",
                "body": "the corrected spec"
            }),
        )
        .await;
        assert_eq!(updated["itemKey"], "denkhaus/work#1");
        assert_eq!(updated["title"], "Item 1 (corrected)");
        assert_eq!(updated["body"], "the corrected spec");

        // A title-only edit leaves the body untouched.
        let retitled = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/update",
            &json!({"itemKey": "denkhaus/work#1", "title": "Item 1 (retitled)"}),
        )
        .await;
        assert_eq!(retitled["title"], "Item 1 (retitled)");
        assert_eq!(retitled["body"], "the corrected spec");

        // An empty update is refused before it reaches the tracker.
        let request = Request::builder()
            .method(Method::POST)
            .uri(api("/projects/fabro/work-items/update"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({"itemKey": "denkhaus/work#1"}))
                    .expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn lane_moves_assign_and_clear_the_lane_label() {
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let moved = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/lane",
            &json!({"itemKey": "denkhaus/work#1", "lane": "loop"}),
        )
        .await;
        assert_eq!(moved["itemKey"], "denkhaus/work#1");
        assert_eq!(
            moved["labels"],
            json!(["project:fabro", "lane:loop"]),
            "the lane label lands beside the project label"
        );

        // `null` clears the lane — the tranche model's unassign.
        let cleared = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/lane",
            &json!({"itemKey": "denkhaus/work#1", "lane": null}),
        )
        .await;
        assert_eq!(
            cleared["labels"],
            json!(["project:fabro"]),
            "a null lane removes every lane label"
        );

        // An unknown lane is refused, naming the declared lanes, before
        // the tracker is touched.
        let request = Request::builder()
            .method(Method::POST)
            .uri(api("/projects/fabro/work-items/lane"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({"itemKey": "denkhaus/work#1", "lane": "revisor"}))
                    .expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn lane_moves_refuse_run_workers() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        // The GENERAL lane move stays user-only (work#1065): lane
        // assignment is the user's tranche surface. The one narrow run
        // exception is the relane door (operator decision 2026-12-12,
        // work#2154) — fixed placement, lock-refused, audited; a worker
        // choosing an arbitrary lane is still refused here.
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let refused = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/lane"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "lane": "loop"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    /// The run re-lane door (denkhaus/work#2154, operator decision
    /// 2026-12-12): a run CAN move an unambiguously misrouted item — to
    /// the FIXED placement. The lane label comes off, the `ops` topic
    /// label goes on, and the audit comment names the item, the old
    /// lane, the new placement, the evidence and the run (the
    /// provenance block).
    #[tokio::test]
    async fn a_run_moves_a_misrouted_item_to_the_operator_queue() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![WorkItem {
            item_key:   "denkhaus/work#1".to_string(),
            title:      "Bake the toolchain image".to_string(),
            body:       "the fix surface is the tofu repository".to_string(),
            state:      "open".to_string(),
            labels:     vec!["project:fabro".to_string(), "lane:loop".to_string()],
            priority:   2,
            url:        "https://github.com/denkhaus/work/issues/1".to_string(),
            updated_at: Some(Utc::now()),
            created_at: None,
            closed_at:  None,
        }]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/relane"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "evidence": "the fix lands in the tofu repository"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let moved = response_json(response, StatusCode::OK, "the run re-lane").await;
        let labels = moved["labels"].as_array().expect("the label list");
        assert!(
            !labels.contains(&json!("lane:loop")),
            "the lane label comes off: {labels:?}"
        );
        assert!(
            labels.contains(&json!("ops")),
            "the ops topic label goes on — the fixed placement: {labels:?}"
        );
        assert!(
            labels.contains(&json!("project:fabro")),
            "the project label survives: {labels:?}"
        );

        // The audit trace: the item's comment channel carries the move,
        // provenance-marked with the acting run.
        let written = tracker.written.lock().await;
        let (item_key, body) = written.last().expect("the audit comment");
        assert_eq!(item_key, "denkhaus/work#1");
        assert!(
            body.contains("lane(s) loop"),
            "the comment names the old lane: {body}"
        );
        assert!(
            body.contains("no lane + `ops` label"),
            "the comment names the new placement: {body}"
        );
        assert!(
            body.contains("the fix lands in the tofu repository"),
            "the comment carries the evidence verbatim: {body}"
        );
        assert!(
            body.contains(&format!("worker run {run_id}")),
            "the provenance block names the acting run: {body}"
        );
    }

    /// LOCK WINS: a run cannot move an operator-locked item — 409 with
    /// the lock code, before any tracker read or write; the item's
    /// labels stay untouched.
    #[tokio::test]
    async fn a_run_cannot_move_a_locked_item() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 2)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;
        // The lock is placed through the operator lock door (user-only,
        // work#1420): the injected test user locks the item exactly as
        // an operator would — through the HTTP door, not a store back
        // door.
        let lock_app = fabro_server::test_support::with_test_user(build_test_router(state.clone()));
        let locked = lock_app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/lock"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"itemKey": "denkhaus/work#1"}))
                            .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(locked.status(), StatusCode::OK);
        // The lock door itself reads the tracker (it 404s an unknown
        // key and stamps the lock onto the response item) — the LOCK
        // WINS pin below counts reads from HERE, so it proves the
        // RELANE refusal added none.
        let gets_before_relane = tracker.gets.lock().await.len();

        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/relane"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "evidence": "the fix is outside this repository"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let refused = response_json(response, StatusCode::CONFLICT, "the locked refusal").await;
        assert_eq!(refused["errors"][0]["code"], json!("item_locked"));
        assert!(
            tracker.written.lock().await.is_empty(),
            "no audit comment lands on a refused move"
        );
        assert!(
            tracker.gets.lock().await.len() == gets_before_relane,
            "LOCK WINS refuses before any tracker read of its own, let alone write"
        );
        let items = tracker.items.lock().expect("items lock");
        assert!(
            items[0]
                .labels
                .iter()
                .all(|label| !label.starts_with("lane:") && label != "ops"),
            "the locked item's labels are untouched: {:?}",
            items[0].labels
        );
    }

    /// The evidence sentence is the audit trace's substance: a blank
    /// value is refused 400 before any store or tracker call.
    #[tokio::test]
    async fn a_relane_without_evidence_is_refused_at_the_boundary() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 2)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        for evidence in ["", "   \n"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api("/projects/fabro/work-items/relane"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {tools}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "itemKey": "denkhaus/work#1",
                                "evidence": evidence
                            }))
                            .expect("fixture serializes"),
                        ))
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert!(
            tracker.written.lock().await.is_empty(),
            "no comment lands without evidence"
        );
        assert!(
            tracker.gets.lock().await.is_empty(),
            "the blank-value gate answers 400 before any tracker call"
        );
    }

    /// An unknown item answers 404 — the door names a real item, never
    /// a comment into the void.
    #[tokio::test]
    async fn a_relane_of_an_unknown_item_answers_not_found() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 2)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/relane"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#999",
                            "evidence": "whatever the body says"
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let gets = tracker.gets.lock().await;
        assert_eq!(
            gets.as_slice(),
            ["denkhaus/work#999"],
            "the 404 names a real tracker read — the gates answered before it"
        );
    }

    #[tokio::test]
    async fn priority_moves_swap_the_priority_label() {
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let moved = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/priority",
            &json!({"itemKey": "denkhaus/work#1", "priority": 3}),
        )
        .await;
        assert_eq!(moved["itemKey"], "denkhaus/work#1");
        assert_eq!(moved["priority"], 3);
        assert_eq!(
            moved["labels"],
            json!(["project:fabro", "prio:p3"]),
            "the new priority label lands beside the project label"
        );

        // A second move is a swap, not an accumulate: exactly one
        // `prio:pN` label stays on the item.
        let swapped = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/work-items/priority",
            &json!({"itemKey": "denkhaus/work#1", "priority": 0}),
        )
        .await;
        assert_eq!(
            swapped["labels"],
            json!(["project:fabro", "prio:p0"]),
            "the priority move replaces the old priority label"
        );

        // A priority outside 0-4 is refused before the tracker is
        // touched — the range the create door enforces.
        for bad in [-1, 5] {
            let request = Request::builder()
                .method(Method::POST)
                .uri(api("/projects/fabro/work-items/priority"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"itemKey": "denkhaus/work#1", "priority": bad}))
                        .expect("work-item test step should succeed"),
                ))
                .expect("work-item test step should succeed");
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("work-item test step should succeed");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn priority_moves_refuse_run_workers() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        // The lane-move posture (work#1065): even the run-tools
        // capability must not move priorities — the priority door is
        // the human surface (work#1414).
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        let refused = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/priority"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {tools}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "priority": 2
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn observation_links_refuse_run_workers_on_both_verbs() {
        use fabro_server::test_support::{
            TestAppStateBuilder, build_test_router, create_test_run_with_target,
        };

        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;

        // The link surface is the user's backfill/bench surface (ADR-0038
        // stage 3): even the run-tools capability must not write links —
        // the run-end hook writes them internally server-side instead.
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        for path in ["/work-items/link", "/work-items/unlink"] {
            let refused = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api(&format!("/projects/fabro{path}")))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {tools}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "itemKey": "denkhaus/work#1",
                                "runId": run_id.to_string(),
                                "seq": 1
                            }))
                            .expect("fixture serializes"),
                        ))
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(
                refused.status(),
                StatusCode::FORBIDDEN,
                "{path} must refuse a worker principal before any store call"
            );
        }
    }

    #[tokio::test]
    async fn granting_a_named_item_answers_conflict_when_taken() {
        let tracker = FakeTracker::with_items(vec![item(1, 1), item(2, 2)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        // The goal-named fast path: exactly that item, no priority scan.
        let named = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/claims",
            &json!({
                "itemKey": "denkhaus/work#2",
                "runId": RUN_A,
                "lane": "loop"
            }),
        )
        .await;
        assert_eq!(named["outcome"], "granted");
        assert_eq!(named["claim"]["itemKey"], "denkhaus/work#2");
        assert_eq!(named["item"]["itemKey"], "denkhaus/work#2");

        // A second run naming the SAME item gets a conflict, never a grant.
        let taken = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/claims",
            &json!({
                "itemKey": "denkhaus/work#2",
                "runId": RUN_B,
                "lane": "loop"
            }),
        )
        .await;
        assert_eq!(taken["outcome"], "conflict");
    }

    #[tokio::test]
    async fn next_falls_through_to_a_free_item_while_the_lane_awaits_a_merge() {
        // denkhaus/work#2123: one pending merge must not freeze the whole
        // lane — the picker grants the next free (lower-priority) item
        // instead of answering blocked.
        let tracker = FakeTracker::with_items(vec![item(1, 1), item(2, 2)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        let claim_id = granted["claim"]["claimId"].as_str().unwrap().to_string();

        // The run starts, then ends with an open pull request: the claim
        // awaits its merge.
        json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "active"}),
        )
        .await;
        json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "awaiting_merge", "prUrl": "https://github.com/o/r/pull/9"}),
        )
        .await;

        // The lane still holds a free item: the grant falls through the
        // pending merge and grants it — never blocked.
        let fell_through = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_B, "lane": "loop"}),
        )
        .await;
        assert_eq!(fell_through["outcome"], "granted");
        assert_eq!(fell_through["claim"]["itemKey"], "denkhaus/work#2");

        // Once the blocking claim lands, its item is grantable again.
        json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "landed"}),
        )
        .await;
        let granted_again = json_request(
            app,
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        assert_eq!(granted_again["outcome"], "granted");
        assert_eq!(granted_again["claim"]["itemKey"], "denkhaus/work#1");
    }

    #[tokio::test]
    async fn next_answers_blocked_with_the_declared_park_route_when_the_lane_is_drained() {
        // denkhaus/work#2123 arm 2: a lane with one awaiting_merge claim
        // and NO other free item answers blocked carrying the blocking
        // claim — the declared park route: the merge verdict, not another
        // claim lap, re-opens the lane.
        let tracker = FakeTracker::with_items(vec![item(1, 1)]);
        let app = app_with_tracker(Arc::clone(&tracker)).await;

        let granted = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
        )
        .await;
        let claim_id = granted["claim"]["claimId"].as_str().unwrap().to_string();

        json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "active"}),
        )
        .await;
        json_request(
            app.clone(),
            Method::POST,
            &format!("/claims/{claim_id}/transition"),
            &json!({"state": "awaiting_merge", "prUrl": "https://github.com/o/r/pull/9"}),
        )
        .await;

        // The lane is drained: no free item exists, so the over-cap
        // backpressure state resurfaces as the blocked answer.
        let blocked = json_request(
            app.clone(),
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_B, "lane": "loop"}),
        )
        .await;
        assert_eq!(blocked["outcome"], "blocked");
        assert_eq!(blocked["claim"]["claimId"], claim_id);
        assert_eq!(blocked["claim"]["state"], "awaiting_merge");
        assert_eq!(blocked["claim"]["itemKey"], "denkhaus/work#1");
        assert!(
            blocked["prState"].is_null(),
            "no projection for the blocking run: the PR state stays unobserved"
        );
    }
}

/// The closure-radius gate (ADR-0038): a close whose item has open work
/// items linked to the observations of its runs is refused with the
/// listing; `force` overrides and the response names what the override
/// rode over. The link surface is user-only and idempotent. Seeded
/// end-to-end: claim history (item -> runs), observation records
/// (runs -> observations), links (observations -> items), tracker state
/// (the open filter).
mod closure_radius {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use fabro_server::server::AppState;
    use fabro_server::test_support::{TestAppStateBuilder, build_test_router};
    use fabro_store::platform_records::{
        ObservationRecordedRecord, PlatformRecord, PlatformRecordKind, PlatformRecordStore,
    };
    use fabro_types::RunId;
    use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::helpers::api;

    const CLOSING_RUN: &str = "01JNQVR7M0EJ5GKAT2SC4ERS1Z";

    /// An in-memory tracker: only what the gate reads — `get` (the open
    /// filter) and `close` (the mutation under test).
    struct RadiusTracker {
        items: Mutex<Vec<WorkItem>>,
    }

    impl RadiusTracker {
        fn with_items(items: Vec<WorkItem>) -> Arc<Self> {
            Arc::new(Self {
                items: Mutex::new(items),
            })
        }
    }

    fn item(number: u64, state: &str) -> WorkItem {
        WorkItem {
            item_key:   format!("denkhaus/work#{number}"),
            title:      format!("Item {number}"),
            body:       "the spec".to_string(),
            state:      state.to_string(),
            labels:     vec!["project:fabro".to_string()],
            priority:   2,
            url:        format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }
    }

    #[async_trait]
    impl TrackerProvider for RadiusTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("tracker lock")
                .iter()
                .filter(|item| filter.query.is_none() && item.state == "open")
                .cloned()
                .collect())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("tracker lock")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed by the radius fixtures")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed by the radius fixtures")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            let mut items = self.items.lock().expect("tracker lock");
            if let Some(entry) = items.iter_mut().find(|item| item.item_key == item_key) {
                entry.state = "closed".to_string();
            }
            Ok(())
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn app_with_state(
        tracker: Arc<RadiusTracker>,
    ) -> (axum::Router, Arc<AppState>, PlatformRecordStore) {
        let (store, artifacts) = fabro_server::test_support::test_store_bundle();
        let records = store.run_summary_store().platform_records();
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .store_bundle(store, artifacts)
            .build();
        let app = build_test_router(Arc::clone(&state));
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("project fixture should serialize"),
            ))
            .expect("project fixture should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("project put should run");
        assert_eq!(response.status(), StatusCode::OK);
        (app, state, records)
    }

    async fn json_call(
        app: &axum::Router,
        method: Method,
        path: &str,
        body: &Value,
    ) -> axum::http::Response<Body> {
        let request = Request::builder()
            .method(method)
            .uri(api(path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("radius fixture should serialize"),
            ))
            .expect("radius request should build");
        app.clone()
            .oneshot(request)
            .await
            .expect("radius request should run")
    }

    async fn body_json(response: axum::http::Response<Body>) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("radius response body");
        serde_json::from_slice(&bytes).expect("radius response json")
    }

    /// One painpoint observation record for `run_id` at the next seq —
    /// the run side of the chain, seeded through the production store.
    async fn seed_observation(
        records: &PlatformRecordStore,
        run_id: &str,
        category_painpoint: bool,
    ) -> u64 {
        let run_id: RunId = run_id.parse().expect("fixture run id");
        let record = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  if category_painpoint {
                fabro_types::ObservationCategory::Painpoint
            } else {
                fabro_types::ObservationCategory::Note
            },
            text:      "the gate refused every push because a run PR stayed open".to_string(),
            execution: 1,
            firing:    1,
        });
        let stored = records
            .append(&run_id, &record, None)
            .await
            .expect("observation record seed");
        stored.seq
    }

    /// Seed a DEFERRED observation record (work#1775): the postponed
    /// follow-on work category.
    async fn seed_deferred_observation(records: &PlatformRecordStore, run_id: &str) -> u64 {
        let run_id: RunId = run_id.parse().expect("fixture run id");
        let record = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Deferred,
            text:      "deferred: bump the toolchain image after the release".to_string(),
            execution: 1,
            firing:    1,
        });
        let stored = records
            .append(&run_id, &record, None)
            .await
            .expect("deferred observation record seed");
        stored.seq
    }

    /// Seed a run row with a workflow slug and a terminal status — the
    /// adjudicator-close fixture's way (the orchestration IT precedent).
    /// The slug update is raw SQL on purpose: the intent-created run
    /// carries no slug, and the close authority reads the summary's
    /// slug through the run-summary store.
    async fn seed_adjudicator_run(state: &Arc<AppState>) -> RunId {
        seed_run_in_dir(state, Some(DECLARED_CLOSING_GRANTS)).await
    }

    /// The `[run.grants]` block a closing run's workflow declares
    /// (ADR-0052): the name of the workflow plays no part.
    const DECLARED_CLOSING_GRANTS: &str = "_version = 1\n[run.grants]\nwork_item_close = true\n";

    /// A run created through the intent path with its entrypoint in the
    /// `adjudicator` directory, with or without a workflow definition
    /// beside it.
    async fn seed_run_in_dir(state: &Arc<AppState>, config_toml: Option<&str>) -> RunId {
        fabro_server::test_support::create_test_run_with_workflow_definition(
            state,
            "denkhaus/fabro",
            "denkhaus",
            Some("adjudicator"),
            config_toml,
        )
        .await
    }

    /// The adjudicator closing pass (ADR-0039 stage E): a worker of the
    /// adjudicator workflow closes the item of a run the merger enabled
    /// — the tracker closes and the claim LANDS (merge-complete), never
    /// releases. Every other worker shape refuses: the old own-claim
    /// arm is gone (decision 6 — the adjudicator is the only closer),
    /// and an item whose run is not closable-enabled refuses teaching
    /// the verdict it waits for.
    #[tokio::test]
    async fn the_adjudicator_close_lands_a_closable_enabled_claim() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        let tracker = RadiusTracker::with_items(vec![item(1, "open"), item(2, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let adjudicator = seed_adjudicator_run(&state).await;
        // The develop and merger runs need no run rows: the claim ledger
        // keys on the run id, and the verdict fold keys on the platform
        // record's run id.
        let develop = RunId::new();
        let merger = RunId::new();

        // The develop run holds the claim on item 1.
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({
                    "itemKey": "denkhaus/work#1",
                    "runId": develop.to_string(),
                    "lane": "loop"
                }),
            )
            .await,
        )
        .await;
        let claim_id = granted["claim"]["claimId"]
            .as_str()
            .expect("the seeded claim id")
            .to_string();

        // The merger enabled closable on the develop run.
        records
            .append(
                &develop,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Closable,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  Some(merger),
                }),
                None,
            )
            .await
            .expect("closable verdict seed");

        let close_as = |worker: &RunId, item: &str| {
            let app = app.clone();
            let token = state.test_issue_worker_token_with_run_tools(worker);
            let item = item.to_string();
            async move {
                app.oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api("/projects/fabro/work-items/close"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "itemKey": item,
                                "reason": "landed via merger (stage E closing pass)"
                            }))
                            .expect("close fixture serializes"),
                        ))
                        .expect("close request builds"),
                )
                .await
                .expect("close request runs")
            }
        };

        // The adjudicator closes the merged run's item: OK, and the
        // claim LANDS — the run merged, the item earned its close.
        let closed = close_as(&adjudicator, "denkhaus/work#1").await;
        let close_status = closed.status();
        let close_body = axum::body::to_bytes(closed.into_body(), usize::MAX)
            .await
            .expect("close body");
        assert_eq!(
            close_status,
            StatusCode::OK,
            "the adjudicator closes the closable-enabled item: {}",
            String::from_utf8_lossy(&close_body)
        );
        let claim = body_json(
            json_call(
                &app,
                Method::GET,
                &format!("/claims/{claim_id}"),
                &json!({}),
            )
            .await,
        )
        .await;
        assert_eq!(
            claim["state"], "landed",
            "merge-complete lands the claim, never releases it: {claim}"
        );

        // The land event is its OWN kind (work#1128): exactly one
        // work.landed record with the no-reason payload — a
        // work.released with a reason string must never carry a land.
        let land_records = records
            .read_kind(&develop, PlatformRecordKind::WorkLanded)
            .await
            .expect("work.landed records read");
        assert_eq!(
            land_records.len(),
            1,
            "merge-complete appends exactly one work.landed record"
        );
        let land = serde_json::to_value(&land_records[0].record).expect("record serializes");
        assert_eq!(land["kind"], "work.landed", "the kind is the discriminator");
        assert_eq!(land["claim_id"], claim_id, "the record names the claim");
        assert_eq!(
            land["item_key"], "denkhaus/work#1",
            "the record names the item"
        );
        assert!(
            land.get("reason").is_none(),
            "the land record carries no reason string — the kind is the meaning: {land}"
        );
        let released_after_land = records
            .read_kind(&develop, PlatformRecordKind::WorkReleased)
            .await
            .expect("work.released records read");
        assert!(
            released_after_land.is_empty(),
            "merge-complete never writes work.released — land and release are distinct events"
        );

        // The old own-claim arm is GONE: a non-adjudicator worker close
        // refuses — the adjudicator is the only closer (decision 6).
        let develop_worker = fabro_server::test_support::create_test_run_with_target(
            &state,
            "denkhaus/fabro",
            "denkhaus",
        )
        .await;
        let refused = close_as(&develop_worker, "denkhaus/work#1").await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "a non-adjudicator worker close must refuse"
        );

        // An adjudicator close without closable:enabled refuses,
        // teaching the verdict it waits for.
        let unmerged = RunId::new();
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({
                    "itemKey": "denkhaus/work#2",
                    "runId": unmerged.to_string(),
                    "lane": "loop"
                }),
            )
            .await,
        )
        .await;
        let premature = close_as(&adjudicator, "denkhaus/work#2").await;
        assert_eq!(
            premature.status(),
            StatusCode::FORBIDDEN,
            "closing an item whose run carries no closable verdict must refuse"
        );
        let bytes = axum::body::to_bytes(premature.into_body(), usize::MAX)
            .await
            .expect("refusal body");
        let detail = String::from_utf8_lossy(&bytes);
        assert!(
            detail.contains("closable"),
            "the refusal teaches the verdict it waits for: {detail}"
        );
    }

    /// The adjudicator-verified close (denkhaus/work#1968, ADR-0039
    /// decision 6's second arm): the claim run carries NO closable
    /// verdict (nothing merged — the demand was already on trunk), but
    /// the adjudicator wrote `merge=verified` on it. The close lands
    /// and the claim LANDS with it: the verdict held the claim through
    /// the close (a refusal would have released it first).
    #[tokio::test]
    async fn an_adjudicator_verified_claim_run_closes_without_a_closable_verdict() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        let tracker = RadiusTracker::with_items(vec![item(1, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let adjudicator = seed_adjudicator_run(&state).await;
        let parked = RunId::new();

        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({
                    "itemKey": "denkhaus/work#1",
                    "runId": parked.to_string(),
                    "lane": "loop"
                }),
            )
            .await,
        )
        .await;
        let claim_id = granted["claim"]["claimId"]
            .as_str()
            .expect("the seeded claim id")
            .to_string();

        records
            .append(
                &parked,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Verified,
                    by_run:  Some(adjudicator),
                }),
                None,
            )
            .await
            .expect("verified verdict seed");

        let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
        let closed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/close"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "reason": "adjudicator-verified: already landed in abc1234 (work#1968)"
                        }))
                        .expect("close fixture serializes"),
                    ))
                    .expect("close request builds"),
            )
            .await
            .expect("close request runs");
        let close_status = closed.status();
        let close_body = axum::body::to_bytes(closed.into_body(), usize::MAX)
            .await
            .expect("close body");
        assert_eq!(
            close_status,
            StatusCode::OK,
            "the verified verdict authorizes the close: {}",
            String::from_utf8_lossy(&close_body)
        );
        let claim = body_json(
            json_call(
                &app,
                Method::GET,
                &format!("/claims/{claim_id}"),
                &json!({}),
            )
            .await,
        )
        .await;
        assert_eq!(
            claim["state"], "landed",
            "the adjudicator-verified close lands the claim: {claim}"
        );
    }

    /// The provenance guard (denkhaus/work#1968): the verdict authorizes
    /// the close only when a CLOSE-AUTHORIZED workflow wrote it. A
    /// `verified` record with no writer run, or one a workflow without
    /// `work_item_close` wrote, refuses with the same code the
    /// no-verdict close gets.
    #[tokio::test]
    async fn a_verified_verdict_without_a_close_authorized_writer_closes_nothing() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        let tracker = RadiusTracker::with_items(vec![item(1, "open"), item(2, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let adjudicator = seed_adjudicator_run(&state).await;
        // A run of a workflow that declares nothing (the develop line's
        // shape): it writes no close-authorized verdict.
        let unauthorized = fabro_server::test_support::create_test_run_with_target(
            &state,
            "denkhaus/fabro",
            "denkhaus",
        )
        .await;

        for (number, by_run) in [(1, None), (2, Some(unauthorized))] {
            let parked = RunId::new();
            body_json(
                json_call(
                    &app,
                    Method::POST,
                    "/projects/fabro/claims",
                    &json!({
                        "itemKey": format!("denkhaus/work#{number}"),
                        "runId": parked.to_string(),
                        "lane": "loop"
                    }),
                )
                .await,
            )
            .await;
            records
                .append(
                    &parked,
                    &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                        field: OrchestrationField::Merge,
                        verdict: OrchestrationVerdict::Verified,
                        by_run,
                    }),
                    None,
                )
                .await
                .expect("verified verdict seed");

            let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
            let refused = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api("/projects/fabro/work-items/close"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "itemKey": format!("denkhaus/work#{number}"),
                                "reason": "the lap's own note says so"
                            }))
                            .expect("close fixture serializes"),
                        ))
                        .expect("close request builds"),
                )
                .await
                .expect("close request runs");
            let status = refused.status();
            let bytes = axum::body::to_bytes(refused.into_body(), usize::MAX)
                .await
                .expect("refusal body");
            let detail = String::from_utf8_lossy(&bytes);
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "a verified verdict without a close-authorized writer must refuse: {detail}"
            );
            assert!(
                detail.contains("close_not_closable"),
                "the refusal names the code: {detail}"
            );
        }
    }

    /// The lap's own note is NEVER the marker (denkhaus/work#1968): a
    /// claim run parked with the planner's `already landed:` note on it
    /// — the operator's old closing evidence — refuses the worker close.
    /// Only the adjudicator's verdict vouches.
    #[tokio::test]
    async fn the_laps_own_already_landed_note_authorizes_no_close() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        let tracker = RadiusTracker::with_items(vec![item(1, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let adjudicator = seed_adjudicator_run(&state).await;
        let parked = RunId::new();

        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({
                    "itemKey": "denkhaus/work#1",
                    "runId": parked.to_string(),
                    "lane": "loop"
                }),
            )
            .await,
        )
        .await;
        records
            .append(
                &parked,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Parked,
                    by_run:  Some(adjudicator),
                }),
                None,
            )
            .await
            .expect("parked verdict seed");
        seed_observation(&records, &parked.to_string(), false).await;

        let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
        let refused = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/close"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "reason": "already landed per the note"
                        }))
                        .expect("close fixture serializes"),
                    ))
                    .expect("close request builds"),
            )
            .await
            .expect("close request runs");
        let status = refused.status();
        let bytes = axum::body::to_bytes(refused.into_body(), usize::MAX)
            .await
            .expect("refusal body");
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a parked run's note authorizes no close: {}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// ADR-0052 (denkhaus/work#1716): the engine knows no workflow by
    /// name. A run whose entrypoint sits in the `adjudicator` directory
    /// but whose workflow declares nothing closes no item — the name
    /// that used to be the allowlist authorizes nobody. The refusal
    /// teaches the declaration.
    #[tokio::test]
    async fn a_workflow_named_adjudicator_without_a_declaration_closes_nothing() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        let tracker = RadiusTracker::with_items(vec![item(1, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let named_run = seed_run_in_dir(&state, None).await;
        let develop = RunId::new();
        let merger = RunId::new();

        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({
                    "itemKey": "denkhaus/work#1",
                    "runId": develop.to_string(),
                    "lane": "loop"
                }),
            )
            .await,
        )
        .await;
        assert!(
            granted["claim"]["claimId"].is_string(),
            "the seeded claim grants: {granted}"
        );
        records
            .append(
                &develop,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Closable,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  Some(merger),
                }),
                None,
            )
            .await
            .expect("closable verdict seed");

        let token = state.test_issue_worker_token_with_run_tools(&named_run);
        let refused = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/close"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "reason": "the name alone must not close"
                        }))
                        .expect("close fixture serializes"),
                    ))
                    .expect("close request builds"),
            )
            .await
            .expect("close request runs");
        let status = refused.status();
        let body = body_json(refused).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "the body read: {body}");
        let encoded = body.to_string();
        assert!(
            encoded.contains("close_not_adjudicator") && encoded.contains("run.grants"),
            "the refusal names the rule and the declaration: {encoded}"
        );
    }

    #[tokio::test]
    async fn a_close_over_an_open_radius_is_refused_with_the_listing_and_force_overrides() {
        // Item 1 closes; its run carries one NOTE observation (a note
        // link BLOCKS, work#1434); the observation links to item 2
        // (open — blocks) and item 3 (closed — filtered out of the
        // radius).
        let tracker =
            RadiusTracker::with_items(vec![item(1, "open"), item(2, "open"), item(3, "closed")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;

        // The claim makes item 1 -> CLOSING_RUN a claims-history edge.
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#1", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted", "the claim must land first");

        // A NOTE-category observation: its links BLOCK the close
        // (work#1434 — only painpoint-born links are soft).
        let seq = seed_observation(&records, CLOSING_RUN, false).await;

        // Link both radius items to the observation through the
        // user-only surface — link also proves idempotence here.
        let linked = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        assert_eq!(linked["outcome"], "linked");
        let again = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        assert_eq!(
            again["outcome"], "already_linked",
            "filing dedupes at the link — no second row, a named outcome"
        );
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#3", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        // A self-link (item 1's own observation linked to item 1) is a
        // self-loop, never a self-block.
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#1", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        // Without force: 409, the listing names the OPEN item (2), not
        // the closed one (3), not the item itself (1).
        let refused = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#1", "reason": "landed as abc123"}),
        )
        .await;
        assert_eq!(
            refused.status(),
            StatusCode::CONFLICT,
            "an open closure radius refuses the close"
        );
        let refusal = body_json(refused).await;
        let detail = refusal["errors"][0]["detail"]
            .as_str()
            .expect("the refusal detail");
        assert!(
            detail.contains("denkhaus/work#2"),
            "the refusal lists the open radius item: {detail}"
        );
        assert!(
            !detail.contains("denkhaus/work#3"),
            "a CLOSED linked item is outside the radius: {detail}"
        );
        assert!(
            !detail.contains("denkhaus/work#1 ("),
            "the item itself never blocks itself: {detail}"
        );
        assert!(
            detail.contains("force: true"),
            "the refusal teaches the override: {detail}"
        );

        // With force: the close proceeds and the response names what the
        // override rode over — item 2, still only item 2.
        let forced = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({
                "itemKey": "denkhaus/work#1",
                "reason": "landed as abc123",
                "force": true
            }),
        )
        .await;
        assert_eq!(forced.status(), StatusCode::OK);
        let closed = body_json(forced).await;
        assert_eq!(closed["item"]["itemKey"], "denkhaus/work#1");
        assert_eq!(closed["item"]["state"], "closed");
        let overridden = closed["overriddenRadius"]
            .as_array()
            .expect("the override listing");
        assert_eq!(overridden.len(), 1, "exactly the open item: {closed}");
        assert_eq!(overridden[0]["itemKey"], "denkhaus/work#2");

        // The tracker really closed it.
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#1")
                .await
                .expect("tracker read")
                .expect("item 1")
                .state,
            "closed"
        );
    }

    #[tokio::test]
    async fn a_close_without_radius_links_proceeds_unforced() {
        let tracker = RadiusTracker::with_items(vec![item(5, "open")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#5", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted");

        // An observation WITHOUT links (the stage-3 inert shape: no
        // writer exists yet) and even a link to an already-CLOSED item
        // leave the radius empty.
        let seq = seed_observation(&records, CLOSING_RUN, true).await;
        let mut closed_link_target = item(6, "closed");
        closed_link_target.item_key = "denkhaus/work#6".to_string();
        tracker
            .items
            .lock()
            .expect("tracker lock")
            .push(closed_link_target);
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#6", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        let response = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#5", "reason": "landed as def456"}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "an empty radius never blocks — the gate ships inert (ADR-0038 stage 3)"
        );
        let closed = body_json(response).await;
        assert_eq!(
            closed["overriddenRadius"]
                .as_array()
                .expect("the listing exists")
                .len(),
            0,
            "an unforced close lists nothing"
        );
    }

    /// Soft residuals (work#1434 demand 2): links riding PAINPOINT
    /// observations are painpoint dispositions — independent follow-up
    /// asks — and never block the parent's close. The close proceeds
    /// UNFORCED and the response carries the residual-pointer note; the
    /// radius read partitions the same way (blocking empty, residual
    /// listed). This is the live specimen's shape (#1418 held open by
    /// painpoint-born #1421/#1431 after its fix landed).
    #[tokio::test]
    async fn painpoint_born_links_are_soft_residuals_the_close_rides_over() {
        let tracker = RadiusTracker::with_items(vec![item(7, "open"), item(8, "open")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#7", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted");

        // A PAINPOINT observation: a link to an open item through it is
        // a residual pointer, not a blocker.
        let seq = seed_observation(&records, CLOSING_RUN, true).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#8", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        // The radius read partitions: blocking empty, residual listed.
        let radius = body_json(
            json_call(
                &app,
                Method::GET,
                "/projects/fabro/work-items/denkhaus%2Fwork%237/radius",
                &json!({}),
            )
            .await,
        )
        .await;
        assert_eq!(
            radius["radius"].as_array().map(std::vec::Vec::len),
            Some(0),
            "a painpoint-born link never blocks: {radius}"
        );
        let residual = radius["residualRadius"]
            .as_array()
            .expect("the residual listing exists");
        assert_eq!(
            residual.len(),
            1,
            "exactly the painpoint-linked item: {radius}"
        );
        assert_eq!(residual[0]["itemKey"], "denkhaus/work#8");

        // The close lands UNFORCED — no 409, no churn — and carries the
        // residual-pointer note.
        let response = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#7", "reason": "landed as ghi789"}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a soft radius never refuses the close (work#1434)"
        );
        let closed = body_json(response).await;
        assert_eq!(closed["item"]["itemKey"], "denkhaus/work#7");
        assert_eq!(
            closed["overriddenRadius"]
                .as_array()
                .expect("the override listing exists")
                .len(),
            0,
            "an unforced close overrides nothing: {closed}"
        );
        let note = closed["residualRadius"]
            .as_array()
            .expect("the residual-pointer note exists");
        assert_eq!(note.len(), 1, "the note names the residual: {closed}");
        assert_eq!(note[0]["itemKey"], "denkhaus/work#8");

        // The residual item itself stays open — the note points at
        // follow-up work, it never closes it.
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#8")
                .await
                .expect("tracker read")
                .expect("item 8")
                .state,
            "open"
        );
    }

    /// Soft residuals for the third category (work#1775): links riding
    /// DEFERRED observations — postponed follow-on work — never block
    /// the parent's close either. A new category is BLOCKING by default
    /// in the radius partition, so this pin forces Deferred into the
    /// soft set explicitly: the close proceeds UNFORCED and the radius
    /// read partitions blocking empty, residual listed.
    #[tokio::test]
    async fn deferred_born_links_are_soft_residuals_the_close_rides_over() {
        let tracker = RadiusTracker::with_items(vec![item(9, "open"), item(10, "open")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#9", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted");

        // A DEFERRED observation: a link to an open item through it is
        // a residual pointer, not a blocker.
        let seq = seed_deferred_observation(&records, CLOSING_RUN).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#10", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        // The radius read partitions: blocking empty, residual listed.
        let radius = body_json(
            json_call(
                &app,
                Method::GET,
                "/projects/fabro/work-items/denkhaus%2Fwork%239/radius",
                &json!({}),
            )
            .await,
        )
        .await;
        assert_eq!(
            radius["radius"].as_array().map(std::vec::Vec::len),
            Some(0),
            "a deferred-born link never blocks: {radius}"
        );
        let residual = radius["residualRadius"]
            .as_array()
            .expect("the residual listing exists");
        assert_eq!(
            residual.len(),
            1,
            "exactly the deferred-linked item: {radius}"
        );
        assert_eq!(residual[0]["itemKey"], "denkhaus/work#10");

        // The close lands UNFORCED and carries the residual-pointer
        // note — postponed work must never hold the parent hostage.
        let response = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#9", "reason": "landed as jkl012"}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a deferred-born soft radius never refuses the close (work#1775)"
        );
        let closed = body_json(response).await;
        let note = closed["residualRadius"]
            .as_array()
            .expect("the residual-pointer note exists");
        assert_eq!(note.len(), 1, "the note names the residual: {closed}");
        assert_eq!(note[0]["itemKey"], "denkhaus/work#10");
    }

    /// The released-claim pin (work#1660): a RELEASED claim must never
    /// blind the category resolution. The live specimen: the source
    /// run's claim was released by the fork.45-window disposition
    /// ("claims cleared"), and the then-deployed build classified all
    /// five of the item's links as blocking. The contract: the claim
    /// store keeps released rows, the radius resolves runs over the
    /// WHOLE claim history, and the category map reads the platform
    /// records directly — so the released run's painpoint-born link
    /// rides residual (the residual-pointer note on the close), while a
    /// non-painpoint link from a second released run still blocks
    /// conservatively (the unforced close refuses, force overrides).
    #[tokio::test]
    async fn a_released_claim_run_s_painpoint_born_link_stays_a_residual_pointer() {
        let tracker =
            RadiusTracker::with_items(vec![item(7, "open"), item(8, "open"), item(9, "open")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;

        // The specimen run claims the closing item, then its claim is
        // RELEASED before any close is attempted — the row stays in the
        // claim history (state released, never deleted).
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#7", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted");
        let claim_id = granted["claim"]["claimId"]
            .as_str()
            .expect("the seeded claim id")
            .to_string();
        let released = body_json(
            json_call(
                &app,
                Method::POST,
                &format!("/claims/{claim_id}/release"),
                &json!({"reason": "fork.45-window disposition: claims cleared"}),
            )
            .await,
        )
        .await;
        assert_eq!(
            released["state"], "released",
            "the fixture releases the claim the disposition way"
        );

        // The released run's PAINPOINT observation carries the follow-up
        // link — the residual shape (the live specimen's #1515 and kin).
        let seq = seed_observation(&records, CLOSING_RUN, true).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#8", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        // A second run's NOTE observation carries the other link — the
        // conservative blocker shape (#1410). Its claim is released too:
        // the disposition cleared every claim, none is live at close
        // time.
        let note_run = RunId::new().to_string();
        let granted_note = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#7", "runId": note_run, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted_note["outcome"], "granted");
        let note_claim = granted_note["claim"]["claimId"]
            .as_str()
            .expect("the note run's claim id")
            .to_string();
        let released_note = body_json(
            json_call(
                &app,
                Method::POST,
                &format!("/claims/{note_claim}/release"),
                &json!({"reason": "run ended"}),
            )
            .await,
        )
        .await;
        assert_eq!(released_note["state"], "released");
        let note_seq = seed_observation(&records, &note_run, false).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#9", "runId": note_run, "seq": note_seq}),
            )
            .await,
        )
        .await;

        // The radius read partitions over the released-claim history:
        // the painpoint-born item rides residual, the note-born one
        // blocks.
        let radius = body_json(
            json_call(
                &app,
                Method::GET,
                "/projects/fabro/work-items/denkhaus%2Fwork%237/radius",
                &json!({}),
            )
            .await,
        )
        .await;
        let blocking = radius["radius"].as_array().expect("the blocking listing");
        assert_eq!(
            blocking.len(),
            1,
            "exactly the note-born link blocks: {radius}"
        );
        assert_eq!(blocking[0]["itemKey"], "denkhaus/work#9");
        let residual = radius["residualRadius"]
            .as_array()
            .expect("the residual listing exists");
        assert_eq!(
            residual.len(),
            1,
            "the released run's painpoint-born link stays soft: {radius}"
        );
        assert_eq!(residual[0]["itemKey"], "denkhaus/work#8");

        // The conservative half still holds: the note-born link refuses
        // the UNFORCED close even though every claim is released.
        let unforced = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#7", "reason": "landed as jkl012"}),
        )
        .await;
        assert_eq!(
            unforced.status(),
            StatusCode::CONFLICT,
            "a non-painpoint link still blocks conservatively (work#1660)"
        );

        // The forced close rides over the blocker, and the response
        // names both halves: the overridden blocker AND the
        // residual-pointer note for the released run's painpoint-born
        // link.
        let response = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#7", "reason": "landed as jkl012", "force": true}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a released-claim radius never wedges the close (work#1660)"
        );
        let closed = body_json(response).await;
        let overridden = closed["overriddenRadius"]
            .as_array()
            .expect("the override listing exists");
        assert_eq!(
            overridden.len(),
            1,
            "the forced close overrides exactly the note-born blocker: {closed}"
        );
        assert_eq!(overridden[0]["itemKey"], "denkhaus/work#9");
        let note = closed["residualRadius"]
            .as_array()
            .expect("the residual-pointer note exists");
        assert_eq!(note.len(), 1, "the note names the residual: {closed}");
        assert_eq!(note[0]["itemKey"], "denkhaus/work#8");

        // The close landed: the item is closed, the residual pointers
        // stay open — the note points at follow-up work, it never
        // closes it.
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#7")
                .await
                .expect("tracker read")
                .expect("item 7")
                .state,
            "closed"
        );
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#8")
                .await
                .expect("tracker read")
                .expect("item 8")
                .state,
            "open"
        );
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#9")
                .await
                .expect("tracker read")
                .expect("item 9")
                .state,
            "open"
        );
    }

    #[tokio::test]
    async fn unlink_removes_the_link_and_reports_an_absent_pair() {
        let tracker = RadiusTracker::with_items(vec![item(1, "open"), item(2, "open")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;
        let seq = seed_observation(&records, CLOSING_RUN, true).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;

        let removed = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/unlink",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        assert_eq!(removed["removed"], true);
        let absent = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/unlink",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        assert_eq!(
            absent["removed"], false,
            "unlinking an absent pair reports false, never errors"
        );
    }

    #[tokio::test]
    async fn an_invalid_link_run_id_is_refused_as_a_bad_request() {
        let tracker = RadiusTracker::with_items(vec![item(1, "open")]);
        let (app, _state, _records) = app_with_state(tracker).await;
        let response = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/link",
            &json!({"itemKey": "denkhaus/work#1", "runId": "not-a-run-id", "seq": 1}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// The override is the human surface (rust-security F1): a worker
    /// holding the claim — the exact agent shape — is REFUSED on the
    /// forced close itself, never left to the tool client's pin.
    #[tokio::test]
    async fn a_worker_cannot_force_a_close_over_an_open_radius() {
        use fabro_server::test_support::create_test_run_with_target;

        let tracker = RadiusTracker::with_items(vec![item(1, "open"), item(2, "open")]);
        let (app, state, records) = app_with_state(Arc::clone(&tracker)).await;
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        // A NOTE observation: the link BLOCKS (work#1434), so the force
        // path is the only way past the gate — the shape the worker
        // refusal guards.
        let seq = seed_observation(&records, &run_id.to_string(), false).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#1", "runId": run_id.to_string(), "lane": "loop"}),
            )
            .await,
        )
        .await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#2", "runId": run_id.to_string(), "seq": seq}),
            )
            .await,
        )
        .await;

        let token = state.test_issue_worker_token_with_run_tools(&run_id);
        let forced = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/projects/fabro/work-items/close"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "itemKey": "denkhaus/work#1",
                            "reason": "worker tries to force",
                            "force": true
                        }))
                        .expect("fixture serializes"),
                    ))
                    .expect("request builds"),
            )
            .await
            .expect("forced worker close runs");
        assert_eq!(
            forced.status(),
            StatusCode::FORBIDDEN,
            "the verb itself refuses the worker's force — the guardrail is not client-side"
        );
        // And the refusal left the item open: no silent half-effect.
        assert_eq!(
            tracker
                .get(&fake_project(), "denkhaus/work#1")
                .await
                .expect("tracker read")
                .expect("item 1")
                .state,
            "open"
        );
    }

    fn fake_project() -> WorkProject {
        WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/fabro".to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    /// The radius read door (ADR-0039 stage D): the SAME computation the
    /// close gate enforces, served as its own GET — the adjudicator
    /// fast path's empty-radius check and the operator's view. The
    /// itemKey path segment URL-encodes the `#` (the CLI encodes the
    /// same way).
    #[tokio::test]
    async fn the_radius_get_serves_the_close_gates_computation() {
        let tracker =
            RadiusTracker::with_items(vec![item(1, "open"), item(2, "open"), item(3, "closed")]);
        let (app, _state, records) = app_with_state(Arc::clone(&tracker)).await;

        // No observations, no links: the radius is empty and the item
        // itself serves.
        let empty = body_json(
            json_call(
                &app,
                Method::GET,
                "/projects/fabro/work-items/denkhaus%2Fwork%231/radius",
                &Value::Null,
            )
            .await,
        )
        .await;
        assert_eq!(empty["item"]["itemKey"].as_str(), Some("denkhaus/work#1"));
        assert_eq!(
            empty["radius"].as_array().map(Vec::len),
            Some(0),
            "nothing linked: the radius is empty: {empty}"
        );

        // The close-gate fixture shape: item 1's run NOTE observation
        // (a blocking link, work#1434) links the OPEN item 2 — the
        // radius lists it.
        let granted = body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/claims",
                &json!({"itemKey": "denkhaus/work#1", "runId": CLOSING_RUN, "lane": "loop"}),
            )
            .await,
        )
        .await;
        assert_eq!(granted["outcome"], "granted");
        let seq = seed_observation(&records, CLOSING_RUN, false).await;
        body_json(
            json_call(
                &app,
                Method::POST,
                "/projects/fabro/work-items/link",
                &json!({"itemKey": "denkhaus/work#2", "runId": CLOSING_RUN, "seq": seq}),
            )
            .await,
        )
        .await;
        let radius = body_json(
            json_call(
                &app,
                Method::GET,
                "/projects/fabro/work-items/denkhaus%2Fwork%231/radius",
                &Value::Null,
            )
            .await,
        )
        .await;
        let keys = radius["radius"]
            .as_array()
            .expect("radius array")
            .iter()
            .map(|entry| entry["itemKey"].as_str().expect("item key"))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec!["denkhaus/work#2"],
            "the open blocker lists: {radius}"
        );

        // An unknown item is a 404, not an empty radius.
        let missing = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-items/denkhaus%2Fwork%2399/radius",
            &Value::Null,
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}

/// The close verdict (denkhaus/work#1776, rolling back work#1552): the
/// close door closes on the operator/agent verdict, never on prose
/// parsing — a body's heading or checkbox PRESENCE is not work
/// evidence. A prose body closes, a body whose task list carries
/// unchecked boxes closes the same way, and the close reason travels
/// verbatim (no prose-format decoration); the response schema carries
/// no task-list field.
mod close_verdict {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use fabro_server::server::AppState;
    use fabro_server::test_support::{TestAppStateBuilder, build_test_router};
    use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::helpers::api;

    /// The body of the closing item: a headed task list whose boxes
    /// are mostly UNCHECKED — prose format never gates the close
    /// (denkhaus/work#1776).
    const BODY: &str = "## Closes when\n\n\
                        - [x] the landed half\n\
                        - [ ] the deferred half one\n\
                        - [ ] the deferred half two\n";

    /// An in-memory tracker: `get` serves the item body, `close`
    /// records the reason it was called with (the close comment must
    /// carry the caller's reason verbatim).
    struct TaskListTracker {
        items:  Mutex<Vec<WorkItem>>,
        closes: Mutex<Vec<(String, String)>>,
    }

    fn item(number: u64, body: &str) -> WorkItem {
        WorkItem {
            item_key:   format!("denkhaus/work#{number}"),
            title:      "Multi-part item".to_string(),
            body:       body.to_string(),
            state:      "open".to_string(),
            labels:     vec!["project:fabro".to_string()],
            priority:   2,
            url:        format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }
    }

    #[async_trait]
    impl TrackerProvider for TaskListTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("tracker lock")
                .iter()
                .filter(|item| filter.query.is_none() && item.state == "open")
                .cloned()
                .collect())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("tracker lock")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed by the task-list fixtures")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed by the task-list fixtures")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            item_key: &str,
            reason: &str,
        ) -> anyhow::Result<()> {
            let mut items = self.items.lock().expect("tracker lock");
            if let Some(entry) = items.iter_mut().find(|item| item.item_key == item_key) {
                entry.state = "closed".to_string();
            }
            self.closes
                .lock()
                .expect("tracker lock")
                .push((item_key.to_string(), reason.to_string()));
            Ok(())
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn app_with_tracker(tracker: Arc<TaskListTracker>) -> (axum::Router, Arc<AppState>) {
        let (store, artifacts) = fabro_server::test_support::test_store_bundle();
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .store_bundle(store, artifacts)
            .build();
        let app = build_test_router(Arc::clone(&state));
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("project fixture should serialize"),
            ))
            .expect("project fixture should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("project put should run");
        assert_eq!(response.status(), StatusCode::OK);
        (app, state)
    }

    async fn close_call(app: &axum::Router, body: &Value) -> axum::http::Response<Body> {
        let request = Request::builder()
            .method(Method::POST)
            .uri(api("/projects/fabro/work-items/close"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("close fixture should serialize"),
            ))
            .expect("close request should build");
        app.clone()
            .oneshot(request)
            .await
            .expect("close request should run")
    }

    async fn body_json(response: axum::http::Response<Body>) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("close response body");
        serde_json::from_slice(&bytes).expect("close response json")
    }

    #[tokio::test]
    async fn an_unchecked_task_list_body_closes_without_force() {
        // The work#1552 gate is rolled back (denkhaus/work#1776): the
        // door never reads the body's prose format, so an item whose
        // task list still carries unchecked boxes closes on the
        // caller's verdict alone — no force, no refusal, no decoration.
        let tracker = Arc::new(TaskListTracker {
            items:  Mutex::new(vec![item(1, BODY)]),
            closes: Mutex::new(Vec::new()),
        });
        let (app, _state) = app_with_tracker(Arc::clone(&tracker)).await;
        let closed = close_call(
            &app,
            &json!({"itemKey": "denkhaus/work#1", "reason": "landed as abc123"}),
        )
        .await;
        assert_eq!(
            closed.status(),
            StatusCode::OK,
            "unchecked checkboxes never refuse the close (work#1776)"
        );
        let close = body_json(closed).await;
        assert!(
            close.get("uncheckedParts").is_none(),
            "the response schema carries no task-list field: {close}"
        );
        let closes = tracker.closes.lock().expect("tracker lock");
        let (closed_key, reason) = closes.last().expect("the close reached the tracker");
        assert_eq!(closed_key, "denkhaus/work#1");
        assert_eq!(
            reason, "landed as abc123",
            "the close reason travels verbatim — no prose-format decoration appended"
        );
    }

    #[tokio::test]
    async fn a_prose_body_closes_without_force() {
        // The rule the gate briefly interrupted (denkhaus/work#1776):
        // item text quality is a filing-interview norm, not a
        // machine-checkable format — a bare prose body closes.
        let tracker = Arc::new(TaskListTracker {
            items:  Mutex::new(vec![item(3, "the spec, no task list")]),
            closes: Mutex::new(Vec::new()),
        });
        let (app, _state) = app_with_tracker(Arc::clone(&tracker)).await;
        let closed = close_call(
            &app,
            &json!({"itemKey": "denkhaus/work#3", "reason": "landed"}),
        )
        .await;
        assert_eq!(closed.status(), StatusCode::OK);
    }
}

mod lock_overlay {
    //! The overlay invariant (denkhaus/work#1420, work#1488): EVERY
    //! served-item read door stamps the operator-lock badge from the
    //! store. The lock lives in the store, never in the tracker-shaped
    //! item, so the list door and the single-item doors answer
    //! truthfully — a door cannot forget the badge, and an item that
    //! carries no lock must read as `locked: false`, not as silence.

    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use chrono::Utc;
    use fabro_server::test_support::{TestAppStateBuilder, build_test_router};
    use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::helpers::{api, response_json};

    /// A scripted tracker: two fixed open items, nothing else.
    struct ItemsTracker {
        items: Mutex<Vec<WorkItem>>,
    }

    impl ItemsTracker {
        fn with_items(items: Vec<WorkItem>) -> Arc<Self> {
            Arc::new(Self {
                items: Mutex::new(items),
            })
        }
    }

    fn item(number: u64) -> WorkItem {
        WorkItem {
            item_key:   format!("denkhaus/work#{number}"),
            title:      format!("Item {number}"),
            body:       "the spec".to_string(),
            state:      "open".to_string(),
            labels:     vec!["project:fabro".to_string()],
            priority:   1,
            url:        format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: Some(Utc::now()),
            created_at: None,
            closed_at:  None,
        }
    }

    #[async_trait]
    impl TrackerProvider for ItemsTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            let items = self.items.lock().expect("lock overlay test tracker lock");
            Ok(items
                .iter()
                .filter(|item| item.state == "open")
                .take(filter.limit.max(1))
                .cloned()
                .collect())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("lock overlay test tracker lock")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the lock overlay test creates no items")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the lock overlay test updates no items ({item_key})")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("the lock overlay test closes no items")
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn app() -> axum::Router {
        let state = TestAppStateBuilder::new()
            .work_tracker(
                ItemsTracker::with_items(vec![item(1), item(2)]) as Arc<dyn TrackerProvider>
            )
            .build();
        let app = build_test_router(state);
        put_project(&app).await;
        app
    }

    async fn put_project(app: &axum::Router) {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("lock overlay project fixture should serialize"),
            ))
            .expect("lock overlay request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("lock overlay test step should succeed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn json_call(app: &axum::Router, method: Method, path: &str, body: &Value) -> Value {
        let request = Request::builder()
            .method(method)
            .uri(api(path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("lock overlay body should serialize"),
            ))
            .expect("lock overlay request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("lock overlay test step should succeed");
        response_json(response, StatusCode::OK, "lock overlay door call").await
    }

    async fn list_page(app: &axum::Router) -> Vec<Value> {
        let page = json_call(app, Method::GET, "/projects/fabro/work-items", &json!({})).await;
        page["data"].as_array().expect("the work-item list").clone()
    }

    fn lock_of(served: &Value) -> Value {
        served["locked"].clone()
    }

    /// The invariant, walked through the doors: the list door and both
    /// single-item read doors stamp the badge from the store — before
    /// any lock (truthful `false`), while the lock stands (the locked
    /// item `true`, its lane neighbor `false`), and after the lift
    /// (`false` again). One overlay, one answer, no door exempt.
    #[tokio::test]
    async fn every_served_item_read_door_stamps_the_operator_lock_badge() {
        let app = app().await;

        // Nothing is locked: the badge is stamped, and it reads false —
        // the doors claim the lock state, they never omit it.
        for served in list_page(&app).await {
            assert_eq!(
                lock_of(&served),
                json!(false),
                "the unlocked item must list with the badge stamped false: {served}"
            );
        }
        let fetched = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
        )
        .await;
        assert_eq!(
            lock_of(&fetched),
            json!(false),
            "the item door must stamp the badge false: {fetched}"
        );
        let retrieved = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
        )
        .await;
        assert_eq!(
            lock_of(&retrieved),
            json!(false),
            "the retrieve door must stamp the badge false: {retrieved}"
        );

        // The operator locks item 1: every read door answers truthfully,
        // and the neighbor stays false — the badge is per item, not per
        // project.
        let locked = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/lock",
            &json!({"itemKey": "denkhaus/work#1"}),
        )
        .await;
        assert_eq!(
            lock_of(&locked),
            json!(true),
            "the lock door's own answer reports the placed lock: {locked}"
        );
        let listed = list_page(&app).await;
        let listed_by_key = |key: &str| {
            listed
                .iter()
                .find(|served| served["itemKey"] == json!(key))
                .expect("the listed item")
                .clone()
        };
        assert_eq!(
            lock_of(&listed_by_key("denkhaus/work#1")),
            json!(true),
            "the list door must stamp the placed lock: {listed:?}"
        );
        assert_eq!(
            lock_of(&listed_by_key("denkhaus/work#2")),
            json!(false),
            "the unlocked neighbor must stay false: {listed:?}"
        );
        let fetched = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
        )
        .await;
        assert_eq!(
            lock_of(&fetched),
            json!(true),
            "the item door must stamp the placed lock: {fetched}"
        );
        let retrieved = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
        )
        .await;
        assert_eq!(
            lock_of(&retrieved),
            json!(true),
            "the retrieve door must stamp the placed lock: {retrieved}"
        );

        // The lift: the badge answers false again on every door.
        let unlocked = json_call(
            &app,
            Method::POST,
            "/projects/fabro/work-items/unlock",
            &json!({"itemKey": "denkhaus/work#1"}),
        )
        .await;
        assert_eq!(
            lock_of(&unlocked),
            json!(false),
            "the unlock door's own answer reports the lifted lock: {unlocked}"
        );
        let fetched = json_call(
            &app,
            Method::GET,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
        )
        .await;
        assert_eq!(
            lock_of(&fetched),
            json!(false),
            "the lifted lock must read false at the item door: {fetched}"
        );
    }
}

/// The dependency-edge surface (denkhaus/work#1682): the block and
/// unblock doors, the read overlays (`blockedBy` / `blocks`), the
/// edges read door — and the hard enforcement: an item with an OPEN
/// blocker is skipped by the claim pool, refused by the grant door and
/// refused by the close door (force overrides, the closure-radius
/// posture). A closed blocker makes the edge inert.
mod dep_edges {
    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use fabro_server::test_support::{
        TestAppStateBuilder, build_test_router, create_test_run_with_target,
    };
    use fabro_work::{
        TrackerProvider, WorkItem, WorkItemComment, WorkItemDraft, WorkItemFilter, WorkProject,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::helpers::api;

    const RUN_A: &str = "01JNQVR7M0EJ5GKAT2SC4ERS1Z";

    /// Three open items behind a lock the tests can flip — item 2's
    /// state is the seam the "closed blocker is inert" arm reads.
    struct EdgeItemsTracker {
        items: std::sync::Mutex<Vec<WorkItem>>,
    }

    impl EdgeItemsTracker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                items: std::sync::Mutex::new(vec![item(1), item(2), item(3)]),
            })
        }

        fn set_body(&self, number: u64, body: &str) {
            let mut items = self.items.lock().expect("dep-edge tracker lock");
            let item = items
                .iter_mut()
                .find(|item| item.item_key == format!("denkhaus/work#{number}"))
                .expect("the dep-edge fixture item");
            item.body = body.to_string();
        }

        fn close_item(&self, number: u64) {
            let mut items = self.items.lock().expect("dep-edge tracker lock");
            let item = items
                .iter_mut()
                .find(|item| item.item_key == format!("denkhaus/work#{number}"))
                .expect("the dep-edge fixture item");
            item.state = "closed".to_string();
            item.closed_at = Some(chrono::Utc::now());
        }
    }

    fn item(number: u64) -> WorkItem {
        WorkItem {
            item_key:   format!("denkhaus/work#{number}"),
            title:      format!("Item {number}"),
            body:       "the spec".to_string(),
            state:      "open".to_string(),
            labels:     vec!["project:fabro".to_string(), "lane:loop".to_string()],
            priority:   1,
            url:        format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: Some(chrono::Utc::now()),
            created_at: None,
            closed_at:  None,
        }
    }

    #[async_trait]
    impl TrackerProvider for EdgeItemsTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            let items = self.items.lock().expect("dep-edge tracker lock");
            Ok(items
                .iter()
                .filter(|item| match filter.state {
                    fabro_work::WorkItemStateFilter::Open => item.state == "open",
                    fabro_work::WorkItemStateFilter::Closed => item.state == "closed",
                    fabro_work::WorkItemStateFilter::All => true,
                })
                .take(filter.limit.max(1))
                .cloned()
                .collect())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("dep-edge tracker lock")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the dep-edge test creates no items")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the dep-edge test updates no items")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn list_comments(
            &self,
            _project: &WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Vec<WorkItemComment>> {
            Ok(Vec::new())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn app(tracker: Arc<EdgeItemsTracker>) -> axum::Router {
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state);
        put_project(&app).await;
        app
    }

    async fn put_project(app: &axum::Router) {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("dep-edge project fixture should serialize"),
            ))
            .expect("dep-edge request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("dep-edge test step should succeed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// One door call with a status expectation: OK doors answer their
    /// JSON, refused doors answer (status, body) so the tests can pin
    /// the error code and message.
    async fn door(
        app: &axum::Router,
        method: Method,
        path: &str,
        body: &Value,
        expected: StatusCode,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(api(path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("dep-edge body should serialize"),
            ))
            .expect("dep-edge request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("dep-edge test step should succeed");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("dep-edge body should read");
        let json: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("dep-edge body should be JSON")
        };
        assert_eq!(status, expected, "dep-edge door status: {json}");
        (status, json)
    }

    async fn block(app: &axum::Router, item_key: &str, blocked_by: &str) -> Value {
        let (_, body) = door(
            app,
            Method::POST,
            "/projects/fabro/work-items/block",
            &json!({"itemKey": item_key, "blockedBy": blocked_by}),
            StatusCode::OK,
        )
        .await;
        body
    }

    /// The block/unblock doors round-trip and every read door overlays
    /// the edges — both directions — from the store, the same one
    /// overlay the lock badge rides.
    #[tokio::test]
    async fn block_and_unblock_round_trip_through_the_read_overlays() {
        let tracker = EdgeItemsTracker::new();
        let app = app(Arc::clone(&tracker)).await;

        let blocked = block(&app, "denkhaus/work#1", "denkhaus/work#2").await;
        assert_eq!(
            blocked["blockedBy"],
            json!(["denkhaus/work#2"]),
            "the block door's own answer reports the edge: {blocked}"
        );
        // Idempotent re-add: the same edge answers OK again.
        let again = block(&app, "denkhaus/work#1", "denkhaus/work#2").await;
        assert_eq!(again["blockedBy"], json!(["denkhaus/work#2"]));

        // The single-item read doors stamp both directions.
        let fetched = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%231",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        assert_eq!(fetched["blockedBy"], json!(["denkhaus/work#2"]));
        let blocker = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%232",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        assert_eq!(blocker["blocks"], json!(["denkhaus/work#1"]));

        // The edges read door lists the project's edge set.
        let edges = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/edges",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        let listed_edges = edges["data"].as_array().expect("the edges list").clone();
        assert_eq!(listed_edges.len(), 1, "one edge is listed: {edges}");
        assert_eq!(listed_edges[0]["itemKey"], json!("denkhaus/work#1"));
        assert_eq!(listed_edges[0]["blockedBy"], json!("denkhaus/work#2"));
        assert!(
            listed_edges[0]["createdAt"].is_string(),
            "the edge carries its creation time: {edges}"
        );

        // The lift: the door answers the item without the edge, and the
        // read overlays agree.
        let (_, unblocked) = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/unblock",
            &json!({"itemKey": "denkhaus/work#1", "blockedBy": "denkhaus/work#2"}),
            StatusCode::OK,
        )
        .await;
        // The empty overlay serializes as an absent field (the served
        // item's skip-when-empty), which reads as null here.
        assert!(
            unblocked["blockedBy"].is_null() || unblocked["blockedBy"] == json!([]),
            "the unblock door's own answer reports the lifted edge: {unblocked}"
        );
        let edges = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/edges",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        assert_eq!(edges["data"], json!([]));
    }

    /// The edge set stays a DAG: a self edge and a cycle-closing edge
    /// are refused with 409 `work_edge_cycle`, the message naming the
    /// chain; an unknown endpoint is a 404, never a void edge.
    #[tokio::test]
    async fn cycle_self_and_unknown_edges_are_refused() {
        let tracker = EdgeItemsTracker::new();
        let app = app(Arc::clone(&tracker)).await;

        let (status, body) = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/block",
            &json!({"itemKey": "denkhaus/work#1", "blockedBy": "denkhaus/work#1"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body["errors"][0]["code"] == json!("work_edge_cycle"),
            "the self-loop refusal carries the code: {body}"
        );

        block(&app, "denkhaus/work#1", "denkhaus/work#2").await;
        let (_, body) = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/block",
            &json!({"itemKey": "denkhaus/work#2", "blockedBy": "denkhaus/work#1"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .expect("the refusal message")
                .contains("cycle"),
            "the cycle refusal names the cycle: {body}"
        );

        let (_, body) = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/block",
            &json!({"itemKey": "denkhaus/work#1", "blockedBy": "denkhaus/work#77"}),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .expect("the 404 message")
                .contains("denkhaus/work#77"),
            "the unknown blocker is a 404: {body}"
        );
    }

    /// The hard enforcement, end to end (claim only — the operator
    /// decision of 2026-12-07): while the blocker is open, the pool
    /// skips the item and the grant door refuses it (409 naming the
    /// blocker); the close door stays FREE — ADR-0038's closure radius
    /// already governs closure, and a second gate would double-gate
    /// every landing; a closed blocker makes the edge inert and the
    /// grant wins.
    #[tokio::test]
    async fn open_blockers_refuse_claim_until_the_blocker_closes() {
        let tracker = EdgeItemsTracker::new();
        let first_app = app(Arc::clone(&tracker)).await;
        block(&first_app, "denkhaus/work#1", "denkhaus/work#2").await;

        // The grant door refuses the blocked item, naming the blocker.
        let (_, refused) = door(
            &first_app,
            Method::POST,
            "/projects/fabro/claims",
            &json!({"runId": RUN_A, "itemKey": "denkhaus/work#1", "lane": "loop"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert!(
            refused["errors"][0]["code"] == json!("claim_blocked_by_open")
                && refused["errors"][0]["detail"]
                    .as_str()
                    .expect("the refusal message")
                    .contains("denkhaus/work#2"),
            "the grant refusal names the open blocker: {refused}"
        );

        // The close door stays free while the edge stands (decision 1:
        // no double gate) — the item closes normally.
        let (_, closed) = door(
            &first_app,
            Method::POST,
            "/projects/fabro/work-items/close",
            &json!({"itemKey": "denkhaus/work#1", "reason": "landed"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(
            closed["item"]["itemKey"],
            json!("denkhaus/work#1"),
            "the close lands while the blocked-by edge stands: {closed}"
        );

        // The blocker closes: the edge is inert, the grant wins. A fresh
        // app state would strand the earlier forced close, so this arm
        // runs on its own tracker/project pair.
        let tracker = EdgeItemsTracker::new();
        let second_app = app(Arc::clone(&tracker)).await;
        block(&second_app, "denkhaus/work#1", "denkhaus/work#2").await;
        tracker.close_item(2);
        let (_, granted) = door(
            &second_app,
            Method::POST,
            "/projects/fabro/claims",
            &json!({"runId": RUN_A, "itemKey": "denkhaus/work#1", "lane": "loop"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(
            granted["outcome"],
            json!("granted"),
            "a closed blocker no longer refuses the grant: {granted}"
        );
    }

    /// The trailer backfill (work#1682, decision 3): the refresh door
    /// parses exact Blocked-By: trailer lines from the refreshed items'
    /// bodies into native edges, idempotently. The backfilled edge
    /// enforces at the grant door; an unknown trailer key is skipped
    /// (logged, never a refresh failure); a second refresh is a no-op.
    #[tokio::test]
    async fn the_refresh_backfills_blocked_by_trailers_into_edges() {
        let tracker = EdgeItemsTracker::new();
        tracker.set_body(
            1,
            "the spec\n\nBlocked-By: denkhaus/work#2, denkhaus/work#77\n",
        );
        let app = app(Arc::clone(&tracker)).await;

        let report = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/refresh",
            &json!({"itemKey": "denkhaus/work#1"}),
            StatusCode::OK,
        )
        .await
        .1;
        assert_eq!(
            report["refreshed"],
            json!(1),
            "the single-item refresh ran: {report}"
        );

        // The known trailer key became a native edge and enforces; the
        // unknown key (#77) was skipped without failing the refresh.
        let (_, refused) = door(
            &app,
            Method::POST,
            "/projects/fabro/claims",
            &json!({"runId": RUN_A, "itemKey": "denkhaus/work#1", "lane": "loop"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert!(
            refused["errors"][0]["code"] == json!("claim_blocked_by_open")
                && refused["errors"][0]["detail"]
                    .as_str()
                    .expect("the refusal message")
                    .contains("denkhaus/work#2"),
            "the backfilled edge refuses the grant naming the blocker: {refused}"
        );
        let edges = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/edges",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        let listed = edges["data"].as_array().expect("the edges list").clone();
        assert_eq!(listed.len(), 1, "only the real edge is stored: {edges}");
        assert_eq!(listed[0]["itemKey"], json!("denkhaus/work#1"));
        assert_eq!(listed[0]["blockedBy"], json!("denkhaus/work#2"));

        // The backfill is idempotent: a second refresh stores no
        // duplicate (the store's unique row is the mutex).
        door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/refresh",
            &json!({"itemKey": "denkhaus/work#1"}),
            StatusCode::OK,
        )
        .await;
        let edges = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items/edges",
            &Value::Null,
            StatusCode::OK,
        )
        .await
        .1;
        assert_eq!(
            edges["data"].as_array().expect("the edges list").len(),
            1,
            "the second refresh backfills nothing new: {edges}"
        );
    }

    /// The v1 repo boundary: an edge key naming another tracker repo
    /// would resolve against this repo by bare number — the block door
    /// refuses it loudly (ADR-0058's stage-2 foreign-key resolver is
    /// the escape).
    #[tokio::test]
    async fn a_cross_repo_edge_key_is_refused_at_the_block_door() {
        let app = app(EdgeItemsTracker::new()).await;
        let (_, body) = door(
            &app,
            Method::POST,
            "/projects/fabro/work-items/block",
            &json!({"itemKey": "denkhaus/work#1", "blockedBy": "denkhaus/fabro-proof#2"}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .expect("the refusal message")
                .contains("tracker repo"),
            "the refusal names the repo boundary: {body}"
        );
    }

    /// The pool skips a blocked candidate: with item 1 blocked by the
    /// open item 2, `/next` grants the next landable candidate instead.
    #[tokio::test]
    async fn the_claim_pool_skips_a_blocked_candidate() {
        let tracker = EdgeItemsTracker::new();
        let app = app(Arc::clone(&tracker)).await;
        block(&app, "denkhaus/work#1", "denkhaus/work#2").await;

        let (_, granted) = door(
            &app,
            Method::POST,
            "/projects/fabro/next",
            &json!({"runId": RUN_A, "lane": "loop"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(
            granted["item"]["itemKey"],
            json!("denkhaus/work#2"),
            "the pool must skip the blocked head and grant the next landable item: {granted}"
        );
    }

    /// The list door's `blocked`/`ready` views: `ready` keeps only open
    /// unblocked items, `blocked` keeps the blocked ones, and both are
    /// mutually exclusive.
    #[tokio::test]
    async fn the_list_doors_blocked_and_ready_views_filter_honestly() {
        let tracker = EdgeItemsTracker::new();
        let app = app(Arc::clone(&tracker)).await;
        block(&app, "denkhaus/work#1", "denkhaus/work#2").await;
        tracker.close_item(3);

        let (_, ready) = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items?ready=true",
            &Value::Null,
            StatusCode::OK,
        )
        .await;
        let ready_keys: Vec<Value> = ready["data"]
            .as_array()
            .expect("the ready page")
            .iter()
            .map(|item| item["itemKey"].clone())
            .collect();
        assert_eq!(
            ready_keys,
            vec![json!("denkhaus/work#2")],
            "ready = open and unblocked (the closed item 3 and blocked item 1 drop): {ready}"
        );
        assert!(
            ready["total"].is_null(),
            "the compound filter answers no counting read: {ready}"
        );

        let (_, blocked) = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items?blocked=true",
            &Value::Null,
            StatusCode::OK,
        )
        .await;
        let blocked_keys: Vec<Value> = blocked["data"]
            .as_array()
            .expect("the blocked page")
            .iter()
            .map(|item| item["itemKey"].clone())
            .collect();
        assert_eq!(
            blocked_keys,
            vec![json!("denkhaus/work#1")],
            "blocked names the item with an open blocker: {blocked}"
        );

        let (status, _) = door(
            &app,
            Method::GET,
            "/projects/fabro/work-items?blocked=true&ready=true",
            &Value::Null,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The block surface is the user's, like the lane move: even the
    /// run-tools capability must not write dependency edges.
    #[tokio::test]
    async fn block_and_unblock_refuse_run_workers() {
        let tracker = EdgeItemsTracker::new();
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::clone(&tracker) as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state.clone());
        put_project(&app).await;
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let tools = state.test_issue_worker_token_with_run_tools(&run_id);
        for path in ["/work-items/block", "/work-items/unblock"] {
            let refused = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(api(&format!("/projects/fabro{path}")))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("authorization", format!("Bearer {tools}"))
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "itemKey": "denkhaus/work#1",
                                "blockedBy": "denkhaus/work#2"
                            }))
                            .expect("fixture serializes"),
                        ))
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(
                refused.status(),
                StatusCode::FORBIDDEN,
                "{path} must refuse a worker principal before any store call"
            );
        }
    }
}

/// The list door's sort (denkhaus/work#1853): the `sort` parameter is
/// a column name the tracker port's filter carries, `-` inverts, and
/// the door reads ONE page per request — the pre-#1853 handler
/// accumulated up to three tracker pages of 100 in memory and re-sorted
/// them, so any order was exact only within the first 300 items.
mod list_sort {
    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use fabro_server::test_support::{TestAppStateBuilder, build_test_router};
    use fabro_work::{
        TrackerProvider, WorkItem, WorkItemComment, WorkItemDraft, WorkItemFilter, WorkItemPage,
        WorkProject,
    };
    use serde_json::Value;
    use tokio::sync::Mutex as AsyncMutex;
    use tower::ServiceExt;

    use crate::helpers::{api, response_json};

    const FIRST_ITEM: u64 = 1;
    /// More than the three accumulated tracker pages of the old door.
    const ITEM_COUNT: u64 = 320;

    /// A scripted forge under the materializing adapter, plus a plain
    /// scripted tracker (the one-read pin): both record every filter a
    /// list call received.
    struct RecordingTracker {
        items:  Vec<WorkItem>,
        reads:  AsyncMutex<Vec<WorkItemFilter>>,
        labels: Vec<&'static str>,
    }

    impl RecordingTracker {
        fn new(items: Vec<WorkItem>) -> Arc<Self> {
            Arc::new(Self {
                items,
                reads: AsyncMutex::new(Vec::new()),
                labels: vec!["project:fabro"],
            })
        }

        async fn reads(&self) -> Vec<WorkItemFilter> {
            self.reads.lock().await.clone()
        }

        fn matches(&self, filter: &WorkItemFilter, item: &WorkItem) -> bool {
            let labels_ok = self
                .labels
                .iter()
                .all(|label| item.labels.iter().any(|l| l == label));
            let state_ok = match filter.state {
                fabro_work::WorkItemStateFilter::Open => item.state == "open",
                fabro_work::WorkItemStateFilter::Closed => item.state == "closed",
                fabro_work::WorkItemStateFilter::All => true,
            };
            labels_ok && state_ok
        }
    }

    #[async_trait]
    impl TrackerProvider for RecordingTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            self.reads.lock().await.push(filter.clone());
            Ok(self
                .items
                .iter()
                .filter(|item| self.matches(&filter, item))
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .skip((filter.page.max(1) - 1) * filter.limit.clamp(1, 100))
                .take(filter.limit.clamp(1, 100))
                .collect())
        }

        async fn list_with_total(
            &self,
            _project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<WorkItemPage> {
            self.reads.lock().await.push(filter.clone());
            let items: Vec<WorkItem> = self
                .items
                .iter()
                .filter(|item| self.matches(&filter, item))
                .cloned()
                .collect();
            let total = items.len() as u64;
            let page = filter.page.max(1);
            let limit = filter.limit.clamp(1, 100);
            Ok(WorkItemPage {
                items:           items
                    .into_iter()
                    .skip((page - 1) * limit)
                    .take(limit)
                    .collect(),
                total:           Some(total),
                view_fetched_at: None,
            })
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the recording tracker creates nothing")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the recording tracker updates nothing")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("the recording tracker closes nothing")
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("the recording tracker comments nothing")
        }

        async fn list_comments(
            &self,
            _project: &WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Vec<WorkItemComment>> {
            Ok(Vec::new())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn recording_item(number: u64, priority: i64) -> WorkItem {
        WorkItem {
            item_key: format!("denkhaus/work#{number}"),
            title: format!("Item {number}"),
            body: "the spec".to_string(),
            state: "open".to_string(),
            labels: vec!["project:fabro".to_string()],
            priority,
            url: format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: None,
            created_at: None,
            closed_at: None,
        }
    }

    /// A project of `ITEM_COUNT` open items whose column values are
    /// permuted against the key: the key order, the title order and the
    /// priority order all differ, so a wrong sort key shows.
    fn items() -> Vec<WorkItem> {
        (FIRST_ITEM..=ITEM_COUNT)
            .map(|number| {
                // Titles run backwards against the key; priorities cycle
                // so ties are frequent and the key tie-break shows.
                let title_number = ITEM_COUNT - number;
                let mut item =
                    recording_item(number, i64::try_from(number % 4).expect("a small priority"));
                item.title = format!("Item {title_number:04}");
                // updated_at descends with the key: newest first is the
                // lowest key.
                item.updated_at = Some(
                    chrono::DateTime::from_timestamp_millis(
                        i64::try_from(ITEM_COUNT - number).expect("a small offset"),
                    )
                    .expect("a valid timestamp"),
                );
                item
            })
            .collect()
    }

    async fn get(app: &axum::Router, path: &str) -> Value {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(path))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("work-item test step should succeed"),
        )
        .expect("work-item test step should succeed")
    }

    fn keys(page: &Value) -> Vec<String> {
        page["data"]
            .as_array()
            .expect("the list returns an array")
            .iter()
            .map(|item| {
                item["itemKey"]
                    .as_str()
                    .expect("keys are strings")
                    .to_string()
            })
            .collect()
    }

    async fn put_project(app: &axum::Router) {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// The production composition: the scripted tracker seated UNDER
    /// the materializing adapter, as the server seats the GitHub
    /// adapter.
    async fn app_through_view(tracker: Arc<RecordingTracker>) -> axum::Router {
        let state = TestAppStateBuilder::new()
            .work_tracker_through_view(tracker as Arc<dyn TrackerProvider>)
            .build();
        let app = build_test_router(state);
        put_project(&app).await;
        app
    }

    /// Walk every page of a sorted listing at `limit` and return the
    /// keys in the served order.
    async fn walk(app: &axum::Router, query: &str, limit: u64) -> Vec<String> {
        let mut served = Vec::new();
        let mut cursor = String::new();
        loop {
            let page = get(
                app,
                &format!(
                    "/projects/fabro/work-items?state=all&limit={limit}&cursor={cursor}{query}"
                ),
            )
            .await;
            served.extend(keys(&page));
            match page["nextCursor"].as_str() {
                Some(next) => cursor = next.to_string(),
                None => break,
            }
        }
        served
    }

    /// The exact order over the WHOLE project, across pages: 320 items
    /// at 100 per page is four pages — past the three the old door
    /// accumulated, so page four came back empty and the order of any
    /// column but the two old keys was refused outright.
    #[tokio::test]
    async fn a_sort_is_exact_over_the_whole_project_across_pages() {
        let app = app_through_view(RecordingTracker::new(items())).await;

        for column in [
            "title",
            "-title",
            "key",
            "-key",
            "updated",
            "-updated",
            "priority",
            "-priority",
        ] {
            let served = walk(&app, &format!("&sort={column}"), 100).await;
            // The rule the view promises: by the column (the `-` prefix
            // inverts), ties by item key ascending — the key is an
            // opaque string, so its order is the string's.
            let number = |key: &String| -> u64 { key.rsplit('#').next().unwrap().parse().unwrap() };
            let key_of = |key: &String| -> String {
                match column.trim_start_matches('-') {
                    "title" => format!("Item {:04}", ITEM_COUNT - number(key)),
                    "updated" => format!("{:06}", ITEM_COUNT - number(key)),
                    "priority" => (number(key) % 4).to_string(),
                    "key" => key.clone(),
                    other => panic!("untested column {other}"),
                }
            };
            let mut expected = (FIRST_ITEM..=ITEM_COUNT)
                .map(|n| format!("denkhaus/work#{n}"))
                .collect::<Vec<_>>();
            expected.sort();
            expected.sort();
            if column.starts_with('-') {
                expected.sort_by_key(|key| std::cmp::Reverse(key_of(key)));
            } else {
                expected.sort_by_key(key_of);
            }
            assert_eq!(
                served.len(),
                usize::try_from(ITEM_COUNT).unwrap(),
                "{column}: every item is served"
            );
            assert_eq!(
                served, expected,
                "{column}: the order is exact across pages"
            );
        }
    }

    /// The old values keep their meaning, and an unknown value is
    /// refused naming every column.
    #[tokio::test]
    async fn old_sort_values_keep_their_order_and_unknown_values_name_the_columns() {
        let app = app_through_view(RecordingTracker::new(items())).await;

        // `updated` is oldest first (ascending), `-updated` newest first
        // — the pre-#1853 meaning, unchanged.
        let ascending = keys(
            &get(
                &app,
                "/projects/fabro/work-items?state=all&limit=2&sort=updated",
            )
            .await,
        );
        assert_eq!(
            ascending,
            vec![
                format!("denkhaus/work#{ITEM_COUNT}"),
                format!("denkhaus/work#{}", ITEM_COUNT - 1)
            ],
            "updated sorts oldest first"
        );
        let descending = keys(
            &get(
                &app,
                "/projects/fabro/work-items?state=all&limit=2&sort=-updated",
            )
            .await,
        );
        assert_eq!(descending, vec![
            "denkhaus/work#1".to_string(),
            "denkhaus/work#2".to_string()
        ]);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?sort=size"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let refused = response_json(response, StatusCode::BAD_REQUEST, "unknown sort").await;
        let detail = refused.to_string();
        assert!(
            detail.contains("size"),
            "the refusal names the value: {detail}"
        );
        for column in ["filed", "updated", "priority", "title", "state", "key"] {
            assert!(
                detail.contains(column),
                "the refusal names {column}: {detail}"
            );
        }
    }

    /// The runs list's explicit form: `sort` + `direction` is the same
    /// sort, the `-` prefix wins over a contradicting `direction`, and
    /// an unknown direction is refused.
    #[tokio::test]
    async fn direction_is_the_explicit_form_and_the_prefix_wins() {
        let app = app_through_view(RecordingTracker::new(items())).await;
        let newest = keys(
            &get(
                &app,
                "/projects/fabro/work-items?state=all&limit=2&sort=updated&direction=desc",
            )
            .await,
        );
        assert_eq!(newest, vec![
            "denkhaus/work#1".to_string(),
            "denkhaus/work#2".to_string()
        ]);
        let oldest = keys(
            &get(
                &app,
                "/projects/fabro/work-items?state=all&limit=2&sort=updated&direction=asc",
            )
            .await,
        );
        assert_eq!(oldest, vec![
            format!("denkhaus/work#{ITEM_COUNT}"),
            format!("denkhaus/work#{}", ITEM_COUNT - 1)
        ]);
        // The prefix is the short form of desc, even beside `direction=asc`.
        let prefixed = keys(
            &get(
                &app,
                "/projects/fabro/work-items?state=all&limit=2&sort=-updated&direction=asc",
            )
            .await,
        );
        assert_eq!(prefixed, newest, "the prefix wins");

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api("/projects/fabro/work-items?sort=title&direction=up"))
                    .body(Body::empty())
                    .expect("work-item test step should succeed"),
            )
            .await
            .expect("work-item test step should succeed");
        let refused = response_json(response, StatusCode::BAD_REQUEST, "unknown direction").await;
        let detail = refused.to_string();
        assert!(
            detail.contains("asc") && detail.contains("desc"),
            "the refusal names both directions: {detail}"
        );
    }

    /// The priority filter is an enum, not a free string (work#1669):
    /// a free-form value builds a `prio:<value>` tracker label — a
    /// comma-bearing one would inject labels into the forge query. The
    /// canonical p0-p4 names pass (work#2234: the read side carries
    /// the full family, the same set the write doors accept); everything
    /// else is refused with the enum list.
    #[tokio::test]
    async fn the_priority_filter_is_an_enum() {
        let app = app_through_view(RecordingTracker::new(items())).await;
        // Canonical names are accepted, p4 included (the listing itself
        // is the empty-label arm's business — this asserts no refusal).
        for canonical in ["p1", "p4"] {
            let uri = format!("/projects/fabro/work-items?priority={canonical}");
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(api(&uri))
                        .body(Body::empty())
                        .expect("work-item test step should succeed"),
                )
                .await
                .expect("work-item test step should succeed");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{canonical} is a canonical priority name"
            );
        }

        // (An EMPTY `priority=` reads as unset — the query deserializer
        // drops the empty value; it is not a refusal case.)
        for bad in ["p0,p1", "P0", "urgent", "p5", "p12"] {
            let bad = bad.replace(' ', "%20");
            let uri = format!("/projects/fabro/work-items?priority={bad}");
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(api(&uri))
                        .body(Body::empty())
                        .expect("work-item test step should succeed"),
                )
                .await
                .expect("work-item test step should succeed");
            let refused =
                response_json(response, StatusCode::BAD_REQUEST, "unknown priority").await;
            let detail = refused.to_string();
            assert!(
                detail.contains("p0 | p1 | p2 | p3 | p4"),
                "the refusal names the enum: {detail}"
            );
        }
    }

    /// A warm sorted page costs the forge nothing, the total is exact,
    /// and the answer names the age of the project's view.
    #[tokio::test]
    async fn a_warm_sorted_page_reads_no_forge_and_names_the_view_age() {
        let tracker = RecordingTracker::new(items());
        let app = app_through_view(Arc::clone(&tracker)).await;
        // Warm the view (the first listing seeds it through the forge
        // walk) so the sorted reads are the local assembly.
        let _ = get(&app, "/projects/fabro/work-items?state=all&limit=100").await;
        tracker.reads.lock().await.clear();

        let page = get(
            &app,
            "/projects/fabro/work-items?state=all&sort=title&limit=50&page=3",
        )
        .await;
        assert_eq!(page["data"].as_array().map(Vec::len), Some(50));
        let reads = tracker.reads().await;
        assert!(
            reads.is_empty(),
            "a warm sorted page reads the view only: {reads:?}"
        );
        assert_eq!(page["total"], ITEM_COUNT);
        let fetched = page["viewFetchedAt"]
            .as_str()
            .expect("the view names its age");
        chrono::DateTime::parse_from_rfc3339(fetched).expect("the age is an ISO 8601 timestamp");
    }

    /// A missing value sorts last under both directions at the door:
    /// the undated items close every sorted page walk.
    #[tokio::test]
    async fn an_undated_item_closes_the_walk_in_both_directions() {
        let mut all = items();
        for item in &mut all[..3] {
            item.updated_at = None;
        }
        let app = app_through_view(RecordingTracker::new(all)).await;
        for sort in ["updated", "-updated"] {
            let served = walk(&app, &format!("&sort={sort}"), 100).await;
            assert_eq!(
                served.len(),
                usize::try_from(ITEM_COUNT).unwrap(),
                "{sort}: every item is served"
            );
            let undated: std::collections::HashSet<u64> = served[served.len() - 3..]
                .iter()
                .map(|key| key.rsplit('#').next().unwrap().parse().unwrap())
                .collect();
            assert_eq!(
                undated,
                [1, 2, 3].into_iter().collect(),
                "{sort}: the undated items sort last"
            );
        }
    }
}

/// The linked-runs read (denkhaus/work#1536): the item → runs edge the
/// detail view's panel reads — the runs that claimed the item over the
/// whole claim history, as canonical run summaries, NEWEST FIRST.
mod linked_runs {
    use std::str::FromStr as _;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use chrono::{Duration, Utc};
    use fabro_server::test_support::build_test_router;
    use fabro_store::Database;
    use fabro_types::RunId;
    use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::helpers::{api, response_json, test_settings};

    /// Two run ids with genuinely distinct ULID timestamps (the door's
    /// newest-first order keys on the id's embedded creation instant —
    /// hand-written fixture ids share one millisecond and prove only the
    /// tie-break).
    async fn distinct_run_ids() -> (RunId, RunId) {
        let older = RunId::new();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        (older, RunId::new())
    }

    /// Only what the door and the claim flow touch: fixed items, a real
    /// `get`, and no-op mutations.
    struct LinkedRunsTracker {
        items: Mutex<Vec<WorkItem>>,
    }

    impl LinkedRunsTracker {
        fn with_items(items: Vec<WorkItem>) -> Arc<Self> {
            Arc::new(Self {
                items: Mutex::new(items),
            })
        }
    }

    #[async_trait]
    impl TrackerProvider for LinkedRunsTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("work-item test step should succeed")
                .iter()
                .filter(|item| item.state == "open")
                .cloned()
                .collect())
        }

        async fn list_with_total(
            &self,
            project: &WorkProject,
            filter: WorkItemFilter,
        ) -> anyhow::Result<fabro_work::WorkItemPage> {
            let items = self.list(project, filter).await?;
            Ok(fabro_work::WorkItemPage {
                total: Some(items.len() as u64),
                items,
                view_fetched_at: None,
            })
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(self
                .items
                .lock()
                .expect("work-item test step should succeed")
                .iter()
                .find(|item| item.item_key == item_key)
                .cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the linked-runs tracker creates nothing")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the linked-runs tracker updates nothing")
        }

        async fn set_lane(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _lane: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("the linked-runs tracker moves no lanes")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("the linked-runs tracker closes nothing")
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn list_comments(
            &self,
            _project: &WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Vec<fabro_work::WorkItemComment>> {
            Ok(Vec::new())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn item(number: u64, priority: i64) -> WorkItem {
        WorkItem {
            item_key: format!("denkhaus/work#{number}"),
            title: format!("Item {number}"),
            body: "the spec".to_string(),
            state: "open".to_string(),
            labels: vec!["project:fabro".to_string()],
            priority,
            url: format!("https://github.com/denkhaus/work/issues/{number}"),
            updated_at: Some(Utc::now()),
            created_at: None,
            closed_at: None,
        }
    }

    /// The app over its own store bundle, so the test can seed run rows
    /// the projector's way beside the claims.
    async fn app_with_store(tracker: Arc<LinkedRunsTracker>) -> (axum::Router, Arc<Database>) {
        let (store, artifact_store) = fabro_server::test_support::test_store_bundle();
        let state = fabro_server::test_support::test_app_state_with_store_and_tracker(
            test_settings().server_settings,
            test_settings().manifest_run_defaults,
            5,
            Arc::clone(&store),
            artifact_store,
            tracker as Arc<dyn TrackerProvider>,
        );
        let app = build_test_router(state);
        let project = Request::builder()
            .method(Method::PUT)
            .uri(api("/projects/fabro"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "displayName": "Fabro",
                    "trackerProvider": "github",
                    "trackerRepo": "denkhaus/work",
                    "targetRepo": "denkhaus/fabro",
                    "projectLabel": "project:fabro",
                    "laneLabels": {"loop": "lane:loop"}
                }))
                .expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .clone()
            .oneshot(project)
            .await
            .expect("work-item test step should succeed");
        assert_eq!(response.status(), StatusCode::OK);
        (app, store)
    }

    async fn json_request(app: &axum::Router, method: Method, path: &str, body: &Value) -> Value {
        let request = Request::builder()
            .method(method)
            .uri(api(path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(body).expect("work-item test step should succeed"),
            ))
            .expect("work-item test step should succeed");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("work-item test step should succeed");
        response_json(response, StatusCode::OK, "linked-runs test step").await
    }

    /// Seed a run row the projector's way, created `age` ago — the
    /// creation time the door's newest-first order keys on.
    async fn seed_run_row(store: &Arc<Database>, run_id: &str, age: Duration) {
        use std::collections::HashMap;
        let run_id = RunId::from_str(run_id).expect("the fixture run id parses");
        let mut projection = fabro_types::RunProjection::new(
            "linked runs wire".to_string(),
            fabro_types::RunSpec {
                run_id,
                settings: fabro_types::WorkflowSettings::default(),
                graph: fabro_types::RunGraph::new("test"),
                graph_source: None,
                workflow_slug: None,
                workflow_version_id: None,
                target: None,
                automation: None,
                source_directory: None,
                labels: HashMap::new(),
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            Utc::now() - age,
        );
        projection.status = fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        let pool = store.run_summary_store().pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
            &projection,
        )
        .await
        .expect("seed run row");
        tx.commit().await.expect("seed commit");
    }

    async fn get_runs(app: &axum::Router, item_key: &str) -> Value {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!(
                "/projects/fabro/work-items/runs?itemKey={}",
                urlencode(item_key)
            )))
            .body(Body::empty())
            .expect("linked-runs read request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("linked-runs read should run");
        response_json(response, StatusCode::OK, "linked-runs read").await
    }

    /// The percent-encoding the router's query parser expects for an
    /// opaque key with a slash and a hash.
    fn urlencode(value: &str) -> String {
        value
            .chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' => c.to_string(),
                _ => format!("%{:02X}", c as u32),
            })
            .collect()
    }

    #[tokio::test]
    async fn linked_runs_answer_newest_first_over_the_whole_claim_history() {
        let tracker = LinkedRunsTracker::with_items(vec![item(7, 1), item(8, 1)]);
        let (app, store) = app_with_store(Arc::clone(&tracker)).await;
        let (old_run, new_run) = distinct_run_ids().await;
        let old_run = old_run.to_string();
        let new_run = new_run.to_string();

        // Two runs claimed the item: the first claim was released (the
        // whole claim history counts, ADR-0038), the second stands.
        let first = json_request(
            &app,
            Method::POST,
            "/projects/fabro/claims",
            &json!({"itemKey": "denkhaus/work#7", "runId": old_run, "lane": "loop"}),
        )
        .await;
        assert_eq!(first["outcome"], "granted");
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();
        let released = json_request(
            &app,
            Method::POST,
            &format!("/claims/{claim_id}/release"),
            &json!({"reason": "run failed"}),
        )
        .await;
        assert_eq!(released["state"], "released");
        let second = json_request(
            &app,
            Method::POST,
            "/projects/fabro/claims",
            &json!({"itemKey": "denkhaus/work#7", "runId": new_run, "lane": "loop"}),
        )
        .await;
        assert_eq!(second["outcome"], "granted");

        seed_run_row(&store, &old_run, Duration::hours(3)).await;
        seed_run_row(&store, &new_run, Duration::zero()).await;

        let body = get_runs(&app, "denkhaus/work#7").await;
        let runs = body["runs"]
            .as_array()
            .expect("the response carries the runs array");
        assert_eq!(runs.len(), 2, "both linked runs come back: {body}");
        assert_eq!(
            runs[0]["id"].as_str(),
            Some(new_run.as_str()),
            "the newest run leads the panel: {body}"
        );
        assert_eq!(
            runs[1]["id"].as_str(),
            Some(old_run.as_str()),
            "the released claim's run still rides the history: {body}"
        );
        assert_eq!(
            runs[0]["lifecycle"]["status"]["kind"].as_str(),
            Some("succeeded"),
            "the badge data is the canonical run summary: {body}"
        );
    }

    #[tokio::test]
    async fn an_item_no_run_claimed_answers_the_empty_list_not_a_missing_section() {
        let tracker = LinkedRunsTracker::with_items(vec![item(8, 1)]);
        let (app, _store) = app_with_store(Arc::clone(&tracker)).await;

        let body = get_runs(&app, "denkhaus/work#8").await;
        let runs = body["runs"]
            .as_array()
            .expect("the empty state is an empty array, never a missing field");
        assert_eq!(runs.len(), 0, "an unlinked item answers empty: {body}");
    }

    #[tokio::test]
    async fn an_unknown_item_key_answers_not_found() {
        let tracker = LinkedRunsTracker::with_items(vec![item(8, 1)]);
        let (app, _store) = app_with_store(Arc::clone(&tracker)).await;

        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!(
                "/projects/fabro/work-items/runs?itemKey={}",
                urlencode("denkhaus/work#99")
            )))
            .body(Body::empty())
            .expect("linked-runs read request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("linked-runs read should run");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "an unknown item answers 404 before any runs read"
        );
    }
}
