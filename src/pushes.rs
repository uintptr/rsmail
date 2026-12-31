//! The pushes about new mail that may still show on a phone, each with the messages it is
//! about, so that it can be removed once they are read.
//!
//! Whether a message is still news is not tracked as it changes, but looked up when it is
//! asked: is there an unread copy in the folder it belongs in? A sync may drop and link a
//! message's rows in any order on its way; what counts is where the message ends up.

use rusqlite::{Connection, OptionalExtension, params};

use crate::db::{AccountId, FolderId, MessageId};

/// How long a push is remembered, in seconds: 30 days. ntfy's Android app deletes its
/// notifications after a month by itself.
const KEPT_FOR: i64 = 30 * 24 * 60 * 60;

/// Who marks the mail of a push read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadBy {
    /// The user, who has seen it then.
    User,
    /// A mail rule, for some of it at least: that it is read says nothing.
    Rule,
}

/// SQL: whether push `p` has a message that is news. A folder without a `server_status` is
/// not completely synced (it is being filled again, say), so what it lacks proves nothing;
/// the same goes for a message still on its way, which has no folder. A macro and not a
/// `const`, since `concat!` takes only literals.
macro_rules! has_news {
    () => {
        "EXISTS (SELECT 1 FROM push_messages e LEFT JOIN folders f ON f.id = e.folder_id \
             WHERE e.push_id = p.id AND (f.server_status IS NULL OR (f.role IS NOT 'trash' \
                 AND EXISTS (SELECT 1 FROM folder_messages WHERE message_id = e.message_id \
                     AND folder_id = f.id AND flags & 1 = 0))))"
    };
}

/// Remembers a push that is about to go out, if the account wants its pushes removed again.
/// Run it in a transaction. It also forgets the account's pushes of more than a month ago.
///
/// # Arguments
///
/// * `conn` - Transaction to write with
/// * `account` - The account the mail came to
/// * `inbox` - Its inbox
/// * `messages` - What the push is about. Those not in the inbox are being filed by a rule.
/// * `now` - Unix time in seconds
///
/// # Returns
///
/// The push's ID, for ntfy. `None` when the account has pushes, or their removal, off.
///
/// # Errors
///
/// Returns the database error.
pub fn remember(
    conn: &Connection,
    account: AccountId,
    inbox: FolderId,
    messages: &[MessageId],
    now: i64,
) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("DELETE FROM pushes WHERE account_id = ?1 AND made_at < ?2")?
        .execute(params![account, now.saturating_sub(KEPT_FOR)])?;
    let id: Option<String> = conn
        .prepare_cached(
            "INSERT INTO pushes (id, account_id, ntfy_url, ntfy_topic, made_at) \
             SELECT lower(hex(randomblob(16))), account_id, ntfy_url, ntfy_topic, ?2 \
             FROM notifications WHERE account_id = ?1 AND push AND ntfy_clear RETURNING id",
        )?
        .query_row(params![account, now], |row| row.get(0))
        .optional()?;
    let Some(id) = id else {
        return Ok(None);
    };
    // Two copies of a message that arrive together are one message here.
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO push_messages (push_id, message_id, header, folder_id) \
         SELECT ?1, m.id, m.message_id, (SELECT folder_id FROM folder_messages \
             WHERE message_id = m.id AND folder_id = ?3 LIMIT 1) \
         FROM messages m WHERE m.id = ?2",
    )?;
    for message in messages {
        insert.execute(params![id, message, inbox])?;
    }
    Ok(Some(id))
}

/// Finds the messages of the account's pushes again: those that were downloaded anew, and
/// those that arrived in the folder a rule files them in.
fn locate(conn: &Connection, account: AccountId) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE push_messages SET message_id = (SELECT id FROM messages \
             WHERE account_id = ?1 AND message_id = push_messages.header LIMIT 1) \
         WHERE message_id IS NULL AND header IS NOT NULL \
             AND push_id IN (SELECT id FROM pushes WHERE account_id = ?1)",
    )?
    .execute([account])?;
    // Gmail's All Mail holds a message before it is where a rule files it, and is where it
    // belongs only if it turns up nowhere else.
    conn.prepare_cached(
        "UPDATE push_messages SET folder_id = coalesce((SELECT f.id FROM folder_messages fm \
             JOIN folders f ON f.id = fm.folder_id \
             WHERE fm.message_id = push_messages.message_id \
             ORDER BY f.role IS 'all', f.position LIMIT 1), folder_id) \
         WHERE push_id IN (SELECT id FROM pushes WHERE account_id = ?1) \
             AND (folder_id IS NULL \
                 OR folder_id IN (SELECT id FROM folders WHERE account_id = ?1 AND role = 'all'))",
    )?
    .execute([account])?;
    Ok(())
}

/// Whether a push of the account still has a message that is news; not once it is forgotten.
///
/// # Errors
///
/// Returns the database error.
pub fn is_news(conn: &Connection, account: AccountId, id: &str) -> rusqlite::Result<bool> {
    locate(conn, account)?;
    let news = conn
        .prepare_cached(concat!(
            "SELECT ",
            has_news!(),
            " FROM pushes p WHERE p.id = ?1"
        ))?
        .query_row([id], |row| row.get(0))
        .optional()?;
    Ok(news.unwrap_or(false))
}

/// The account's pushes that are over, newest first, to be removed from the phone: none while
/// the account has pushes, or their removal, off, and none that went to another server or
/// topic than the one it uses now.
///
/// # Errors
///
/// Returns the database error.
pub fn over(conn: &Connection, account: AccountId) -> rusqlite::Result<Vec<String>> {
    locate(conn, account)?;
    conn.prepare_cached(concat!(
        "SELECT p.id FROM pushes p JOIN notifications n ON n.account_id = p.account_id \
             AND n.ntfy_url = p.ntfy_url AND n.ntfy_topic = p.ntfy_topic \
         WHERE p.account_id = ?1 AND n.push AND n.ntfy_clear AND NOT ",
        has_news!(),
        " ORDER BY p.made_at DESC"
    ))?
    .query_map([account], |row| row.get(0))?
    .collect()
}

/// Notes where a push goes, which the user may have changed since the mail came.
///
/// # Errors
///
/// Returns the database error.
pub fn goes_to(conn: &Connection, id: &str, url: &str, topic: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE pushes SET ntfy_url = ?2, ntfy_topic = ?3 WHERE id = ?1")?
        .execute([id, url, topic])?;
    Ok(())
}

/// Forgets a push that is gone from the phone, or cannot be removed from it.
///
/// # Errors
///
/// Returns the database error.
pub fn forget(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM pushes WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{FolderId, UserId, test_connection};
    use crate::mailbox::{self, FolderPlan, MessageFlag, NewMessage};
    use crate::remote::{Flags, Role};

    const NOW: i64 = 1_800_000_000;

    /// An account whose mail goes to the ntfy topic `mail`.
    fn pushing_account(conn: &Connection) -> (UserId, AccountId) {
        conn.execute_batch(
            "INSERT INTO users (id, username) VALUES (1, 'joe');
             INSERT INTO accounts (id, user_id, label, email, login, password_enc, imap_host,
                 imap_port, smtp_host, smtp_port)
                 VALUES (1, 1, 'x', 'x@example.com', 'x', X'', 'h', 1, 'h', 1);
             INSERT INTO notifications (account_id, push, ntfy_url, ntfy_topic, ntfy_detail,
                 ntfy_open) VALUES (1, 1, 'https://ntfy.example.com', 'mail', 'full', 'rsmail');",
        )
        .expect("rows inserted");
        (UserId::from(1), AccountId::from(1))
    }

    /// Gives the account an inbox, All Mail and a folder "Lists", all completely synced.
    pub(crate) fn folders(conn: &Connection, account: AccountId) -> [FolderId; 3] {
        let plans = [
            ("INBOX", Some(Role::Inbox)),
            ("All", Some(Role::All)),
            ("Lists", None),
        ]
        .map(|(name, role)| FolderPlan {
            name: name.to_owned(),
            display_name: name.to_owned(),
            depth: 0,
            position: 0,
            role,
            within: None,
        });
        let made = mailbox::reconcile_folders(conn, account, &plans).expect("folders");
        let ids = [made[0].id, made[1].id, made[2].id];
        for id in ids {
            synced(conn, id);
        }
        ids
    }

    /// Notes that a folder is completely synced, as the end of its sync does.
    fn synced(conn: &Connection, folder: FolderId) {
        conn.execute(
            "UPDATE folders SET server_status = 'x' WHERE id = ?1",
            [folder],
        )
        .expect("noted");
    }

    /// Stores a message, in no folder. `header` is its Message-ID; it may have none.
    pub(crate) fn message(
        conn: &Connection,
        account: AccountId,
        header: Option<&str>,
    ) -> MessageId {
        let message = NewMessage {
            message_id: header.map(ToOwned::to_owned),
            ..NewMessage::default()
        };
        mailbox::insert_message(conn, account, &message).expect("inserted")
    }

    /// Puts a message in a folder, under its id as its UID.
    pub(crate) fn put(conn: &Connection, id: MessageId, folder: FolderId, flags: Flags) {
        mailbox::link(conn, folder, uid(id), id, 0, flags).expect("linked");
    }

    fn uid(id: MessageId) -> u32 {
        u32::try_from(i64::from(id)).expect("small")
    }

    /// The server says that a message was read in a folder.
    fn read_there(conn: &Connection, id: MessageId, folder: FolderId) {
        let known = mailbox::known_flags(conn, folder).expect("read");
        mailbox::apply_flag_changes(conn, folder, &known, &[(uid(id), Flags::SEEN)])
            .expect("applied");
    }

    fn unread(conn: &Connection, account: AccountId, folder: FolderId) -> MessageId {
        let id = message(conn, account, None);
        put(conn, id, folder, Flags::default());
        id
    }

    /// An account with folders, to push about.
    struct Fixture {
        conn: Connection,
        user: UserId,
        account: AccountId,
        inbox: FolderId,
        all: FolderId,
        lists: FolderId,
    }

    impl Fixture {
        fn new() -> Self {
            let conn = test_connection();
            let (user, account) = pushing_account(&conn);
            let [inbox, all, lists] = folders(&conn, account);
            Self {
                conn,
                user,
                account,
                inbox,
                all,
                lists,
            }
        }

        fn push(&self, messages: &[MessageId]) -> String {
            remember(&self.conn, self.account, self.inbox, messages, NOW)
                .expect("remembered")
                .expect("pushes are on")
        }

        fn is_news(&self, id: &str) -> bool {
            is_news(&self.conn, self.account, id).expect("read")
        }

        fn over(&self) -> Vec<String> {
            over(&self.conn, self.account).expect("read")
        }

        /// The user reads a message in rsmail.
        fn read(&self, id: MessageId) {
            mailbox::set_flag(&self.conn, self.user, id, MessageFlag::Seen, true).expect("read");
        }
    }

    #[test]
    fn a_push_is_over_once_all_its_messages_are_read_or_out_of_the_inbox() {
        let test = Fixture::new();
        let Fixture {
            conn, user, inbox, ..
        } = &test;
        let ids: Vec<MessageId> = (0..5).map(|_| unread(conn, test.account, *inbox)).collect();
        let several = test.push(&ids);
        let last = test.push(&ids[4..]);

        mailbox::set_flag(conn, *user, ids[4], MessageFlag::Flagged, true).expect("starred");
        test.read(ids[0]);
        read_there(conn, ids[1], *inbox);
        mailbox::unlink(conn, *user, ids[2], *inbox).expect("moved here");
        mailbox::remove_uids(conn, *inbox, &[uid(ids[3])]).expect("deleted elsewhere");
        let before = test.over();
        test.read(ids[4]);

        assert_eq!(before.first(), None, "one message is still unread");
        let mut done = test.over();
        done.sort_unstable();
        let mut both = vec![several.clone(), last];
        both.sort_unstable();
        assert_eq!(done, both);
        forget(conn, &several).expect("forgotten");
        assert!(!test.is_news(&several));
        assert_eq!(test.over().len(), 1);
    }

    #[test]
    fn mail_that_a_rule_filed_is_news_until_it_is_read_or_gone_there() {
        let test = Fixture::new();
        let Fixture { conn, lists, .. } = &test;
        // On their way to "Lists", so in no folder yet.
        let ids = [(); 4].map(|()| message(conn, test.account, None));
        let pushes = ids.map(|id| test.push(&[id]));
        let news = || pushes.each_ref().map(|id| test.is_news(id));

        let on_the_way = news();
        // The last was read in another app before rsmail found it there.
        for (id, flags) in ids.into_iter().zip([Flags::default(); 3]) {
            put(conn, id, *lists, flags);
        }
        put(conn, ids[3], *lists, Flags::SEEN);
        let filed = news();
        test.read(ids[0]);
        mailbox::unlink(conn, test.user, ids[1], *lists).expect("deleted here");

        assert_eq!(on_the_way, [true; 4]);
        assert_eq!(filed, [true, true, true, false]);
        assert_eq!(news(), [false, false, true, false]);
    }

    #[test]
    fn gmails_all_mail_counts_only_for_mail_that_is_nowhere_else() {
        let test = Fixture::new();
        let Fixture {
            conn, all, lists, ..
        } = &test;
        let [to_lists, to_all] = [(); 2].map(|()| message(conn, test.account, None));
        for id in [to_lists, to_all] {
            put(conn, id, *all, Flags::default());
        }
        let pushes = [to_lists, to_all].map(|id| test.push(&[id]));
        let news = || pushes.each_ref().map(|id| test.is_news(id));

        let on_the_way = news();
        put(conn, to_lists, *lists, Flags::default());
        read_there(conn, to_all, *all);
        let one_read = news();
        // Out of its label, but All Mail keeps everything.
        mailbox::remove_uids(conn, *lists, &[uid(to_lists)]).expect("label removed");

        assert_eq!(on_the_way, [true, true]);
        assert_eq!(one_read, [true, false]);
        assert_eq!(news(), [false, false]);
    }

    #[test]
    fn a_message_that_is_downloaded_anew_stays_news() {
        let test = Fixture::new();
        let Fixture {
            conn,
            inbox,
            lists,
            account,
            ..
        } = &test;
        let old = message(conn, *account, Some("a@x"));
        put(conn, old, *inbox, Flags::default());
        let pushed = test.push(&[old]);
        // Filed, and without the Message-ID that would tell its new copy.
        let nameless = message(conn, *account, None);
        let filed = test.push(&[nameless]);

        mailbox::reset_folder(conn, *inbox, 2).expect("renumbered");
        let emptied = test.over();
        let new = message(conn, *account, Some("a@x"));
        put(conn, new, *inbox, Flags::default());
        synced(conn, *inbox);
        mailbox::delete_orphans(conn, &[nameless]).expect("purged after the move");
        let refilled = test.over();
        test.read(new);

        assert_eq!(emptied.first(), None, "the inbox is being filled again");
        assert_eq!(refilled.first(), None);
        assert_eq!(test.over(), [pushed]);
        assert!(test.is_news(&filed), "nobody knows, so it stays");
        let copy = unread(conn, *account, *lists);
        test.read(copy);
        assert!(test.is_news(&filed));
    }

    #[test]
    fn a_folder_that_is_looked_at_again_keeps_its_news() {
        let test = Fixture::new();
        let Fixture { conn, lists, .. } = &test;
        let id = message(conn, test.account, None);
        let push = test.push(&[id]);
        put(conn, id, *lists, Flags::default());
        assert!(test.is_news(&push));

        mailbox::detach_messages(conn, *lists).expect("detached");
        let detached = test.is_news(&push);
        put(conn, id, *lists, Flags::default());
        synced(conn, *lists);

        assert!(detached && test.is_news(&push));
    }

    #[test]
    fn a_second_copy_in_the_inbox_is_still_news() {
        let test = Fixture::new();
        let Fixture { conn, inbox, .. } = &test;
        let id = unread(conn, test.account, *inbox);
        mailbox::link(conn, *inbox, 100, id, 0, Flags::default()).expect("a second copy");
        // Twice in the list, as two copies that arrive together are.
        let push = test.push(&[id, id]);

        mailbox::remove_uids(conn, *inbox, &[100]).expect("one deleted");
        let one_left = test.is_news(&push);
        mailbox::remove_uids(conn, *inbox, &[uid(id)]).expect("both deleted");

        assert!(one_left);
        assert_eq!(test.over(), [push]);
    }

    #[test]
    fn nothing_is_removed_with_the_switch_off_or_from_another_topic() {
        let test = Fixture::new();
        let set = |change: &str| {
            test.conn
                .execute(&format!("UPDATE notifications SET {change}"), [])
                .expect("changed");
        };
        let remember_at = |now| remember(&test.conn, test.account, test.inbox, &[], now);
        let id = test.push(&[]);

        assert_eq!(test.over(), [id.as_str()]);
        for (change, back) in [
            ("ntfy_clear = 0", "ntfy_clear = 1"),
            ("push = 0", "push = 1"),
            ("ntfy_topic = 'other'", "ntfy_topic = 'mail'"),
            (
                "ntfy_url = 'https://ntfy.sh'",
                "ntfy_url = 'https://ntfy.example.com'",
            ),
        ] {
            set(change);
            assert_eq!(test.over().first(), None, "{change}");
            set(back);
        }
        for off in ["ntfy_clear = 0", "ntfy_clear = 1, push = 0"] {
            set(off);
            assert_eq!(remember_at(NOW).expect("run"), None);
        }
        set("push = 1");
        assert_eq!(test.over(), [id.as_str()], "still known");
        let next_month = remember_at(NOW + KEPT_FOR + 1).expect("run").expect("on");
        assert_eq!(test.over(), [next_month], "the old one is forgotten");
    }
}
