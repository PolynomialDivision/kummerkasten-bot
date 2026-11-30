//! Who may use the Kummerkasten: whoever is joined to one of the authorized
//! rooms *right now*, as the homeserver says: asked again before every
//! action, never remembered. When the server can't answer, nothing is
//! allowed; callers tell that apart from "not joined" so a hiccup doesn't
//! lock anyone out for good.

use std::future::Future;

use anyhow::Result;
use mxbot_common::{
    matrix_sdk::{
        ruma::{OwnedRoomId, RoomId, UserId},
        Client,
    },
    private,
};

/// Membership as the server sees it (a seam for tests).
pub trait Membership: Sync {
    fn is_joined(&self, room: &RoomId, user: &UserId) -> impl Future<Output = Result<bool>> + Send;
}

/// Asked of the homeserver ([`private::membership_now`]): a refusal is a no; only no answer is
/// an error.
impl Membership for Client {
    async fn is_joined(&self, room: &RoomId, user: &UserId) -> Result<bool> {
        match private::membership_now(self, room, user).await {
            private::Membership::Joined => Ok(true),
            private::Membership::NotJoined => Ok(false),
            private::Membership::Unknown => {
                anyhow::bail!("the server did not answer whether {user} is in {room}")
            }
        }
    }
}

/// Joined to at least one of `rooms` right now.
#[cfg(test)]
pub async fn authorized<M: Membership>(
    membership: &M,
    rooms: &[OwnedRoomId],
    user: &UserId,
) -> bool {
    joined_rooms(membership, rooms, user)
        .await
        .is_ok_and(|joined| !joined.is_empty())
}

/// Which of `rooms` `user` is joined to right now (for targets like "the
/// members of Kitchen 2"). Empty: no access. `Err`: the server couldn't say
/// for one of them, so the list may be short (and a target missed).
pub async fn joined_rooms<M: Membership>(
    membership: &M,
    rooms: &[OwnedRoomId],
    user: &UserId,
) -> Result<Vec<String>> {
    let mut joined = Vec::new();
    for room in rooms {
        match membership.is_joined(room, user).await {
            Ok(true) => joined.push(room.to_string()),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(room = %room, %error, "Could not check a membership");
                anyhow::bail!("the server could not say whether {user} is in {room}");
            }
        }
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mxbot_common::matrix_sdk::ruma::{room_id, user_id, OwnedUserId};
    use std::{collections::HashSet, sync::Mutex};

    #[derive(Default)]
    struct Server {
        joined: Mutex<HashSet<(OwnedRoomId, OwnedUserId)>>,
        broken: Mutex<HashSet<OwnedRoomId>>,
    }

    impl Membership for Server {
        fn is_joined(
            &self,
            room: &RoomId,
            user: &UserId,
        ) -> impl Future<Output = Result<bool>> + Send {
            let broken = self.broken.lock().unwrap().contains(room);
            let joined = self
                .joined
                .lock()
                .unwrap()
                .contains(&(room.to_owned(), user.to_owned()));
            async move {
                if broken {
                    anyhow::bail!("server says no")
                }
                Ok(joined)
            }
        }
    }

    #[tokio::test]
    async fn membership_is_checked_every_time_and_errors_lock() {
        let server = Server::default();
        let house = room_id!("!house:x").to_owned();
        let floor = room_id!("!floor2:x").to_owned();
        let rooms = vec![house.clone(), floor.clone()];
        let alice = user_id!("@alice:x");
        assert!(!authorized(&server, &rooms, alice).await);
        server
            .joined
            .lock()
            .unwrap()
            .insert((floor.clone(), alice.to_owned()));
        // A member of any authorized room may use it.
        assert!(authorized(&server, &rooms, alice).await);
        assert_eq!(
            joined_rooms(&server, &rooms, alice).await.unwrap(),
            [floor.to_string()]
        );
        // A room that isn't authorized doesn't count.
        assert!(!authorized(&server, std::slice::from_ref(&house), alice).await);
        // Leaving locks it again, at the very next check.
        server.joined.lock().unwrap().clear();
        assert!(!authorized(&server, &rooms, alice).await);
        // If the server can't answer, the answer is no.
        server
            .joined
            .lock()
            .unwrap()
            .insert((floor.clone(), alice.to_owned()));
        server.broken.lock().unwrap().insert(floor);
        assert!(!authorized(&server, &rooms, alice).await);
        // ... and the caller can tell it from "not joined".
        assert!(joined_rooms(&server, &rooms, alice).await.is_err());
    }

    /// Asked of the homeserver: a refusal (403) is a no, only no answer (a 5xx of an overload)
    /// is "could not say" (before: both "could not say").
    #[tokio::test]
    async fn a_refused_membership_question_is_a_no_only_no_answer_is_unsure() {
        use mxbot_common::testing::{wiremock, MatrixMockServer};
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let answer =
            |room: &str, status: u16| {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path_regex(format!(
                        r"/rooms/{room}/state/m\.room\.member/"
                    )))
                    .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(
                        serde_json::json!({"errcode": "M_FORBIDDEN", "error": "no"}),
                    ))
            };
        answer("!refused:x", 403).mount(server.server()).await;
        answer("!busy:x", 503).mount(server.server()).await;
        let alice = user_id!("@alice:x");
        assert!(!client
            .is_joined(room_id!("!refused:x"), alice)
            .await
            .unwrap());
        assert!(client.is_joined(room_id!("!busy:x"), alice).await.is_err());
    }
}
