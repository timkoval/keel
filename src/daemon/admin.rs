//! Admin frame dispatch: typed reads and the generic route fallback.

use super::*;

pub(super) fn admin_response(shared: &Arc<Shared>, request: &keel_wire::AdminRequest) -> Response {
    use keel_wire::AdminRequest as Typed;
    match request {
        Typed::Status => status_response(shared),
        Typed::Doctor => doctor_response(shared),
        Typed::List { state } => list_response(shared, state.as_deref()),
        Typed::Item { id } => {
            if render::safe_id(id) {
                item_response(shared, id)
            } else {
                missing(id)
            }
        }
        Typed::Board => board_json_response(shared),
        Typed::Card { id } => card_id_json_response(shared, id),
        Typed::Review { item_id, job_id } => review_ids_json_response(shared, item_id, job_id),
        Typed::Queue { name } => match name.as_str() {
            "plan-review" => queue_json_response(shared, QueueKind::Plan),
            "feedback" => queue_json_response(shared, QueueKind::Feedback),
            other => missing(other),
        },
        Typed::Resolve { id } => resolve_response(shared, Some(id)),
        Typed::AskTarget { id } => ask_target_response(shared, Some(id)),
        Typed::Worker { id, role } => worker_response(shared, Some(id), Some(role)),
        Typed::Calendar { from, to } => calendar_list_response(
            shared,
            &[("from".to_string(), from.clone()), ("to".to_string(), to.clone())],
        ),
        Typed::Route {
            surface,
            method,
            path,
            body,
        } => {
            let (path, query) = http::split_target(path);
            let mut headers = Vec::new();
            if !surface.is_empty() {
                headers.push(("x-keel-surface".to_string(), surface.clone()));
            }
            let req = Request {
                method: method.clone(),
                path,
                query,
                headers,
                body: body.as_bytes().to_vec(),
            };
            route_unix(&req, shared)
        }
    }
}

fn route_unix(req: &Request, shared: &Arc<Shared>) -> Response {
    if let Some(response) = super::artifacts_http::route_unix(req, shared) {
        return response;
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/items") => create_response(shared, &req.body),
        ("GET", "/v1/items") => list_response(shared, http::query(&req.query, "state")),
        ("GET", "/v1/status") => status_response(shared),
        ("GET", "/v1/board") => board_json_response(shared),
        ("GET", "/v1/projects") => super::projects::list_response(shared),
        ("GET", path) if path.starts_with("/v1/projects/") => {
            super::projects::show_response(shared, path)
        }
        ("GET", path) if path.starts_with("/v1/cards/") => card_json_response(shared, path),
        ("GET", path) if path.starts_with("/v1/reviews/") => review_json_response(shared, path),
        ("GET", "/v1/queues/plan-review") => queue_json_response(shared, QueueKind::Plan),
        ("GET", "/v1/queues/feedback") => queue_json_response(shared, QueueKind::Feedback),
        ("GET", "/v1/doctor") => doctor_response(shared),
        ("GET", "/v1/resolve") => resolve_response(shared, http::query(&req.query, "id")),
        ("GET", "/v1/ask-target") => ask_target_response(shared, http::query(&req.query, "id")),
        ("GET", "/v1/worker") => worker_response(
            shared,
            http::query(&req.query, "id"),
            http::query(&req.query, "role"),
        ),
        ("GET", "/v1/calendar") => calendar_list_response(shared, &req.query),
        ("POST", "/v1/calendar") => calendar_add_response(shared, &req.body),
        ("GET", path) if path.starts_with("/v1/calendar/") => {
            calendar_get_response(shared, path)
        }
        ("POST", path) if path.starts_with("/v1/calendar/") => {
            calendar_action_response(shared, path, &req.body)
        }
        ("DELETE", path) if path.starts_with("/v1/calendar/") => {
            calendar_delete_response(shared, path)
        }
        ("POST", path) => {
            if let Some((id, action)) = v1_message_route(path) {
                return message_action(shared, id, action, req);
            }
            match action_route(path) {
                Some((target, id, action)) => mutate_response(shared, req, target, id, action),
                None => missing(path),
            }
        }
        ("GET", path) if path.starts_with("/v1/lease/") => {
            let id = &path["/v1/lease/".len()..];
            if id.is_empty() || id.contains('/') || !render::safe_id(id) {
                return missing(id);
            }
            lease_response(shared, id)
        }
        ("GET", path) if path.starts_with("/v1/items/") => {
            let id = &path["/v1/items/".len()..];
            if id.contains('/') || !render::safe_id(id) {
                return missing(id);
            }
            item_response(shared, id)
        }
        ("GET", _) => missing(&req.path),
        _ => method_not_allowed("GET, POST"),
    }
}
