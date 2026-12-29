//! Rollout history and job re-runs, decided before anything is written.
//!
//! Both are client-side operations in kubectl as well: `rollout undo` reads the
//! ReplicaSets the controller kept as history, and `create job --from` copies a
//! template. Cairn does the same, and keeps the decision here — pure functions
//! over the objects the store already holds — so the view only carries out the
//! result and the rules can be tested without a cluster.

use serde_json::{Map, Value, json};

use crate::object::{Resource, jstr};

/// The controller stamps every ReplicaSet it keeps, and the Deployment itself,
/// with `deployment.kubernetes.io/revision`.
pub const REVISION_ANNOTATION: &str = "deployment.kubernetes.io/revision";

/// One point in a Deployment's history.
#[derive(Clone, Debug, PartialEq)]
pub struct Revision {
    pub revision: i64,
    /// The ReplicaSet that now stands for this revision.
    pub name: String,
    pub template: Value,
}

pub fn revision_of(resource: &Resource) -> Option<i64> {
    let value = resource
        .raw
        .get("metadata")
        .and_then(|metadata| metadata.get("annotations"))
        .and_then(|annotations| annotations.get(REVISION_ANNOTATION))
        .and_then(|value| value.as_str())?;
    value.trim().parse().ok()
}

/// The newest revision older than the Deployment's current one — exactly what
/// `kubectl rollout undo` restores. `None` means there is no history, which is
/// the honest answer for a Deployment that has only ever had one revision.
pub fn previous_revision(deployment: &Resource, replicasets: &[Resource]) -> Option<Revision> {
    if deployment.kind != "Deployment" {
        return None;
    }
    let current = revision_of(deployment)?;
    let mut best: Option<Revision> = None;
    for replicaset in replicasets {
        if replicaset.kind != "ReplicaSet" || !owned_by(replicaset, deployment) {
            continue;
        }
        let Some(revision) = revision_of(replicaset) else {
            continue;
        };
        if revision >= current {
            continue;
        }
        let Some(template) = replicaset
            .raw
            .get("spec")
            .and_then(|spec| spec.get("template"))
        else {
            continue;
        };
        if best
            .as_ref()
            .map(|best| revision > best.revision)
            .unwrap_or(true)
        {
            best = Some(Revision {
                revision,
                name: replicaset.name.clone(),
                template: template.clone(),
            });
        }
    }
    best
}

/// The history entry to restore: one explicit revision when the operator (or
/// the assistant) named one, otherwise the previous revision.
pub fn target_revision(
    deployment: &Resource,
    replicasets: &[Resource],
    wanted: Option<i64>,
) -> Option<Revision> {
    let Some(wanted) = wanted else {
        return previous_revision(deployment, replicasets);
    };
    if deployment.kind != "Deployment" || wanted < 1 {
        return None;
    }
    replicasets.iter().find_map(|replicaset| {
        if replicaset.kind != "ReplicaSet" || !owned_by(replicaset, deployment) {
            return None;
        }
        if revision_of(replicaset) != Some(wanted) {
            return None;
        }
        let template = replicaset.raw.get("spec")?.get("template")?.clone();
        Some(Revision {
            revision: wanted,
            name: replicaset.name.clone(),
            template,
        })
    })
}

/// `ownerReferences` is the only link the garbage collector trusts, so it is the
/// only one a rollback should trust. A name prefix alone can match a ReplicaSet
/// that belongs to a different Deployment.
fn owned_by(replicaset: &Resource, deployment: &Resource) -> bool {
    replicaset
        .raw
        .get("metadata")
        .and_then(|metadata| metadata.get("ownerReferences"))
        .and_then(|owners| owners.as_array())
        .map(|owners| {
            owners.iter().any(|owner| {
                owner.get("uid").and_then(|uid| uid.as_str()) == Some(deployment.uid.as_str())
                    && owner.get("kind").and_then(|kind| kind.as_str()) == Some("Deployment")
                    && owner.get("controller").and_then(|c| c.as_bool()) != Some(false)
            })
        })
        .unwrap_or(false)
}

/// The object to PUT for a rollback: the Deployment as it is, with the chosen
/// revision's pod template. `rollout undo` replaces the template wholesale
/// rather than merging, so fields dropped since that revision come back and
/// fields added after it go away — a merge patch would leave the newer fields
/// behind and produce a revision that never existed.
pub fn rollback_body(deployment: &Resource, revision: &Revision) -> Value {
    let mut value = deployment.raw.as_ref().clone();
    if let Some(spec) = value.get_mut("spec").and_then(|spec| spec.as_object_mut()) {
        spec.insert("template".to_string(), revision.template.clone());
    }
    value
}

/// What the simulator does with a rollback: restore the template, move the
/// revision annotation forward, and leave it there. A real controller would
/// also create the ReplicaSet for the new revision; the simulator has no
/// controller, so it records the decision and nothing else.
pub fn simulated_rollback(deployment: &Resource, revision: &Revision) -> Value {
    let mut value = rollback_body(deployment, revision);
    let next = revision_of(deployment).unwrap_or(revision.revision) + 1;
    let metadata = value
        .get_mut("metadata")
        .and_then(|metadata| metadata.as_object_mut());
    if let Some(metadata) = metadata {
        let annotations = metadata
            .entry("annotations".to_string())
            .or_insert_with(|| json!({}));
        if let Some(annotations) = annotations.as_object_mut() {
            annotations.insert(REVISION_ANNOTATION.to_string(), json!(next.to_string()));
        }
    }
    value
}

/// A rerun is a new object, never a restart of the old one: a Job's pod
/// template is immutable once created. `{base}-rerun`, `{base}-rerun-2`, …
pub fn unique_job_name(base: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let first = format!("{base}-rerun");
    if !taken(&first) {
        return first;
    }
    let mut ordinal = 2;
    loop {
        let candidate = format!("{base}-rerun-{ordinal}");
        if !taken(&candidate) {
            return candidate;
        }
        ordinal += 1;
    }
}

/// A Job that carries out the same work again, built from an existing Job's
/// spec. The selector and the controller-generated labels are dropped: they
/// encode the *old* Job's identity, and the controller assigns new ones.
pub fn job_from_job(job: &Resource, name: &str) -> Option<Value> {
    if job.kind != "Job" {
        return None;
    }
    let spec = job.raw.get("spec")?;
    let mut out = Map::new();
    for field in JOB_SPEC_FIELDS {
        if let Some(value) = spec.get(*field) {
            out.insert((*field).to_string(), value.clone());
        }
    }
    let template = out.get("template")?.as_object()?.clone();
    out.insert("template".into(), clean_template(template));

    Some(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": job.namespace,
            "labels": job.raw.get("metadata").and_then(|m| m.get("labels")).cloned().unwrap_or(json!({})),
            "annotations": {"cairn.io/rerun-of": job.name},
        },
        "spec": Value::Object(out),
    }))
}

/// A one-off Job from a CronJob's `jobTemplate` — `kubectl create job
/// --from=cronjob/…`, which is how an operator answers "run this now".
pub fn job_from_cronjob(cronjob: &Resource, name: &str) -> Option<Value> {
    if cronjob.kind != "CronJob" {
        return None;
    }
    let template = cronjob
        .raw
        .get("spec")
        .and_then(|spec| spec.get("jobTemplate"))?;
    let mut spec = template.get("spec")?.as_object()?.clone();
    if let Some(pod_template) = spec.get("template").and_then(|t| t.as_object()) {
        spec.insert("template".into(), clean_template(pod_template.clone()));
    }
    spec.remove("selector");
    spec.remove("manualSelector");

    Some(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": cronjob.namespace,
            "labels": template.get("metadata").and_then(|m| m.get("labels")).cloned().unwrap_or(json!({})),
            "annotations": {
                "cronjob.kubernetes.io/instantiate": "manual",
                "cairn.io/run-of": cronjob.name,
            },
        },
        "spec": Value::Object(spec),
    }))
}

/// What a re-run copies from a Job's spec. `selector` and `manualSelector` are
/// deliberately absent: a fresh Job must let the controller own them.
const JOB_SPEC_FIELDS: &[&str] = &[
    "parallelism",
    "completions",
    "backoffLimit",
    "activeDeadlineSeconds",
    "ttlSecondsAfterFinished",
    "completionMode",
    "suspend",
    "podFailurePolicy",
    "template",
];

fn clean_template(mut template: Map<String, Value>) -> Value {
    if let Some(metadata) = template.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        if let Some(labels) = metadata.get_mut("labels").and_then(|l| l.as_object_mut()) {
            labels.remove("controller-uid");
            labels.remove("batch.kubernetes.io/controller-uid");
            labels.remove("job-name");
            labels.remove("batch.kubernetes.io/job-name");
        }
        // A copied creationTimestamp is a lie about when this pod template was
        // written and some API servers reject it.
        metadata.remove("creationTimestamp");
    }
    Value::Object(template)
}

/// The image a template runs, for the confirmation line in the drawer.
pub fn template_image(template: &Value) -> Option<String> {
    template
        .get("spec")
        .and_then(|spec| spec.get("containers"))
        .and_then(|containers| containers.as_array())
        .and_then(|containers| containers.first())
        .and_then(|container| jstr(container, "image"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(kind: &'static str, value: Value) -> Resource {
        Resource::parse(kind, value).expect("valid object")
    }

    fn deployment(uid: &str, revision: i64) -> Resource {
        resource(
            "Deployment",
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "web",
                    "namespace": "shop",
                    "uid": uid,
                    "annotations": {REVISION_ANNOTATION: revision.to_string()},
                },
                "spec": {
                    "replicas": 2,
                    "selector": {"matchLabels": {"app": "web"}},
                    "template": {
                        "metadata": {"labels": {"app": "web"}},
                        "spec": {"containers": [{"name": "web", "image": "web:3"}]},
                    },
                },
            }),
        )
    }

    fn replicaset(uid: &str, owner: &str, revision: Option<i64>, image: &str) -> Resource {
        let mut metadata = json!({
            "name": format!("web-{uid}"),
            "namespace": "shop",
            "uid": uid,
            "ownerReferences": [{
                "apiVersion": "apps/v1",
                // The owner of a history ReplicaSet is the Deployment.
                "kind": "Deployment",
                "name": "web",
                "uid": owner,
                "controller": true,
            }],
        });
        if let Some(revision) = revision {
            metadata["annotations"] =
                json!({REVISION_ANNOTATION: revision.to_string()});
        }
        resource(
            "ReplicaSet",
            json!({
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "metadata": metadata,
                "spec": {
                    "replicas": 0,
                    "template": {
                        "metadata": {"labels": {"app": "web"}},
                        "spec": {"containers": [{"name": "web", "image": image}]},
                    },
                },
            }),
        )
    }

    #[test]
    fn the_previous_revision_is_the_newest_one_below_the_current() {
        let current = deployment("dep-1", 4);
        let history = vec![
            replicaset("rs-1", "dep-1", Some(1), "web:1"),
            replicaset("rs-3", "dep-1", Some(3), "web:2"),
            replicaset("rs-4", "dep-1", Some(4), "web:3"),
        ];
        let target = previous_revision(&current, &history).expect("a previous revision");
        assert_eq!(target.revision, 3);
        assert_eq!(template_image(&target.template).as_deref(), Some("web:2"));
    }

    #[test]
    fn history_from_another_deployment_is_ignored() {
        let current = deployment("dep-1", 2);
        let history = vec![
            replicaset("rs-x", "dep-2", Some(1), "other:1"),
            replicaset("rs-y", "dep-1", Some(1), "web:1"),
        ];
        let target = previous_revision(&current, &history).expect("a previous revision");
        assert_eq!(target.name, "web-rs-y");
    }

    #[test]
    fn a_single_revision_has_nothing_to_roll_back_to() {
        let current = deployment("dep-1", 1);
        let history = vec![replicaset("rs-1", "dep-1", Some(1), "web:1")];
        assert!(previous_revision(&current, &history).is_none());
        assert!(previous_revision(&current, &[]).is_none());
    }

    #[test]
    fn a_rollback_replaces_the_whole_template() {
        let current = deployment("dep-1", 2);
        let old = replicaset("rs-1", "dep-1", Some(1), "web:1");
        let target = previous_revision(&current, &vec![old]).expect("a previous revision");
        let body = rollback_body(&current, &target);
        assert_eq!(template_image(&body["spec"]["template"]).as_deref(), Some("web:1"));
        // The rest of the object travels unchanged, including the resourceVersion
        // a PUT needs.
        assert_eq!(body["metadata"]["uid"], "dep-1");
    }

    #[test]
    fn the_simulator_restores_the_template_and_moves_the_revision_forward() {
        let current = deployment("dep-1", 3);
        let old = replicaset("rs-1", "dep-1", Some(2), "web:2");
        let target = previous_revision(&current, &vec![old]).expect("a previous revision");
        let value = simulated_rollback(&current, &target);
        assert_eq!(
            template_image(&value["spec"]["template"]).as_deref(),
            Some("web:2")
        );
        assert_eq!(value["metadata"]["annotations"][REVISION_ANNOTATION], "4");
        // The original object is untouched: a rollback is a new value, like
        // every other write in the store.
        assert_eq!(
            current.raw["metadata"]["annotations"][REVISION_ANNOTATION],
            "3"
        );
    }

    #[test]
    fn a_job_rerun_drops_the_old_identity() {        let job = resource(
            "Job",
            json!({
                "apiVersion": "batch/v1",
                "kind": "Job",
                "metadata": {"name": "migrate", "namespace": "shop", "labels": {"app": "migrate"}},
                "spec": {
                    "backoffLimit": 2,
                    "selector": {"matchLabels": {"controller-uid": "abc"}},
                    "manualSelector": true,
                    "template": {
                        "metadata": {
                            "labels": {
                                "controller-uid": "abc",
                                "job-name": "migrate",
                                "app": "migrate",
                            },
                            "creationTimestamp": Value::Null,
                        },
                        "spec": {"restartPolicy": "Never", "containers": [{"name": "m", "image": "migrate:1"}]},
                    },
                },
                "status": {"succeeded": 1},
            }),
        );
        let value = job_from_job(&job, "migrate-rerun").expect("a new job");
        assert_eq!(value["metadata"]["name"], "migrate-rerun");
        assert_eq!(value["spec"]["backoffLimit"], 2);
        assert!(value["spec"].get("selector").is_none());
        assert!(value["spec"].get("manualSelector").is_none());
        assert!(value.get("status").is_none());
        assert_eq!(template_image(&value["spec"]["template"]).as_deref(), Some("migrate:1"));
        let labels = &value["spec"]["template"]["metadata"]["labels"];
        assert!(labels.get("controller-uid").is_none());
        assert!(labels.get("job-name").is_none());
        assert_eq!(labels["app"], "migrate");
    }

    #[test]
    fn a_cronjob_run_now_copies_its_job_template() {
        let cronjob = resource(
            "CronJob",
            json!({
                "apiVersion": "batch/v1",
                "kind": "CronJob",
                "metadata": {"name": "nightly", "namespace": "shop"},
                "spec": {
                    "schedule": "0 2 * * *",
                    "jobTemplate": {
                        "metadata": {"labels": {"app": "nightly"}},
                        "spec": {
                            "backoffLimit": 1,
                            "template": {
                                "spec": {
                                    "restartPolicy": "OnFailure",
                                    "containers": [{"name": "n", "image": "nightly:7"}],
                                },
                            },
                        },
                    },
                },
            }),
        );
        let value = job_from_cronjob(&cronjob, "nightly-manual").expect("a job");
        assert_eq!(value["metadata"]["name"], "nightly-manual");
        assert_eq!(value["metadata"]["labels"]["app"], "nightly");
        assert_eq!(
            value["metadata"]["annotations"]["cronjob.kubernetes.io/instantiate"],
            "manual"
        );
        assert_eq!(value["spec"]["backoffLimit"], 1);
        assert_eq!(template_image(&value["spec"]["template"]).as_deref(), Some("nightly:7"));
    }

    #[test]
    fn rerun_names_never_collide() {
        let taken = ["migrate-rerun".to_string()];
        let name = unique_job_name("migrate", &|candidate| taken.iter().any(|t| t == candidate));
        assert_eq!(name, "migrate-rerun-2");
    }

    #[test]
    fn target_revision_accepts_an_explicit_number_and_rejects_unknown_ones() {
        let deploy = deployment("d1", 3);
        let rs = |rev: i64, uid: &str| {
            resource(
                "ReplicaSet",
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "ReplicaSet",
                    "metadata": {
                        "name": format!("web-{rev}"),
                        "namespace": "shop",
                        "uid": uid,
                        "annotations": {REVISION_ANNOTATION: rev.to_string()},
                        "ownerReferences": [
                            {"kind": "Deployment", "name": "web", "uid": "d1", "controller": true}
                        ],
                    },
                    "spec": {
                        "template": {
                            "spec": {"containers": [{"name": "web", "image": format!("web:{rev}")}]}
                        }
                    },
                }),
            )
        };
        let history = vec![rs(1, "rs1"), rs(2, "rs2")];
        assert_eq!(
            target_revision(&deploy, &history, None).map(|revision| revision.revision),
            Some(2)
        );
        let explicit = target_revision(&deploy, &history, Some(1)).expect("revision 1");
        assert_eq!(explicit.revision, 1);
        assert_eq!(explicit.name, "web-1");
        assert!(target_revision(&deploy, &history, Some(9)).is_none());
        assert!(target_revision(&deploy, &history, Some(0)).is_none());
    }
}
