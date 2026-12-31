//! The server rail supplies the scope missing from Desktop's member rows.
//! Keep these labels out of the shared cache used by DMs and profiles.

use std::sync::{
   LazyLock,
   Mutex,
   OnceLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
   mpsc,
};

use phoenix_runtime::{
   Decoration,
   GuildMember,
   OwnerCrown,
   Rendered,
   wasm::decorations::members::{
      self,
      Published,
   },
};

use super::{
   MAX_CACHE_ENTRIES,
   MIN_SNOWFLAKE,
   Place,
   Row,
};
use crate::{
   accessories::RenderedAccessory,
   cache::{
      BoundedCache,
      batch,
   },
};

struct Rows {
   guild:  Option<u64>,
   labels: BoundedCache<Labels>,
}

struct Labels {
   crown: OwnerCrown,
   /// An empty vector is a completed render without a label. None is in flight.
   items: Option<Vec<Label>>,
}

/// A row the worker still has to answer for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingRender {
   member:   GuildMember,
   revision: u64,
   crown:    OwnerCrown,
}

#[derive(Clone)]
struct Label {
   decorator: u64,
   item:      RenderedAccessory,
}

impl Label {
   fn new(rendered: &Rendered) -> Self {
      Self {
         decorator: rendered.decorator,
         item:      RenderedAccessory::guild_member(rendered),
      }
   }
}

/// `published` with what `drawn` has from the decorators that didn't answer.
fn merge(published: &Published, mut drawn: Vec<Label>) -> Vec<Label> {
   drawn.retain(|label| !published.answered.contains(&label.decorator));
   drawn.extend(published.labels.iter().map(Label::new));
   // Ids rise in the order decorators register, which settles ties.
   drawn.sort_by_key(|label| (label.item.priority, label.decorator));
   drawn
}

impl Rows {
   fn new() -> Self {
      Self {
         guild:  None,
         labels: BoundedCache::new(MAX_CACHE_ENTRIES),
      }
   }

   fn select(&mut self, guild: Option<u64>) -> bool {
      let guild = guild.filter(|&id| id >= MIN_SNOWFLAKE);
      if self.guild == guild {
         return false;
      }
      self.guild = guild;
      // Clearing preserves the revision counter, including on A -> B -> A.
      self.labels.clear();
      true
   }

   fn lookup(
      &mut self,
      row: Row,
      user: u64,
      tx: &mpsc::Sender<u64>,
   ) -> Option<Vec<RenderedAccessory>> {
      let Row::Member(crown) = row else {
         return None;
      };
      let member = GuildMember {
         guild: self.guild?,
         user,
      };
      // A publication supersedes even a completed worker result. In particular,
      // an empty answer may revoke a label or hide a duplicate native crown.
      let labels = match members::published(Decoration::GuildMemberName, member, crown) {
         Some(published) if published.complete => merge(&published, Vec::new()),
         Some(published) => merge(&published, self.drawn(user, crown, tx)),
         None => self.drawn(user, crown, tx),
      };
      (!labels.is_empty()).then(|| labels.into_iter().map(|label| label.item).collect())
   }

   /// What the worker drew for `user`, asking it when that is unknown.
   fn drawn(&mut self, user: u64, crown: OwnerCrown, tx: &mpsc::Sender<u64>) -> Vec<Label> {
      if let Some(cached) = self.labels.get(user)
         && cached.crown == crown
      {
         return cached.items.clone().unwrap_or_default();
      }
      if tx.send(user).is_ok() {
         self.labels.insert(user, Labels { crown, items: None });
      } else {
         log::error!("desktop members: guild decoration worker stopped");
      }
      Vec::new()
   }

   /// A worker's older answer would come back once a label is evicted. False
   /// when none of `members` are in the server showing.
   fn published(&mut self, members: &[GuildMember]) -> bool {
      let mut showing = false;
      for &GuildMember { guild, user } in members {
         if self.guild == Some(guild) {
            self.labels.remove(user);
            showing = true;
         }
      }
      showing
   }

   fn pending(&self, user: u64) -> Option<PendingRender> {
      let cached = self.labels.get(user)?;
      if cached.items.is_some() {
         return None;
      }
      Some(PendingRender {
         member:   GuildMember {
            guild: self.guild?,
            user,
         },
         revision: self.labels.revision(user)?,
         crown:    cached.crown,
      })
   }

   /// False when `render` was asked for again or given up since.
   fn publish(&mut self, render: PendingRender, items: Vec<Label>) -> bool {
      let labels = Labels {
         crown: render.crown,
         items: Some(items),
      };
      self
         .labels
         .replace_at(render.member.user, render.revision, labels)
         .is_some()
   }
}

pub struct GuildMembers {
   installed: AtomicBool,
   rows:      LazyLock<Mutex<Rows>>,
   worker:    OnceLock<mpsc::Sender<u64>>,
}

pub static GUILD_MEMBERS: GuildMembers = GuildMembers {
   installed: AtomicBool::new(false),
   rows:      LazyLock::new(|| Mutex::new(Rows::new())),
   worker:    OnceLock::new(),
};

pub(super) fn active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::GuildMemberName)
}

impl GuildMembers {
   pub(super) fn installed(&self) {
      self.installed.store(true, Ordering::Release);
   }

   pub fn ready(&'static self) -> bool {
      if !self.installed.load(Ordering::Acquire) || !crate::folder_toggle::tracks_selection() {
         return false;
      }
      // Serialize registration. A failed start leaves the next attempt free to
      // retry.
      let Ok(_guard) = self.rows.lock() else {
         return false;
      };
      if self.worker.get().is_some() {
         return true;
      }
      let (tx, rx) = mpsc::channel();
      if let Err(err) = std::thread::Builder::new()
         .name("sunbird-guild-members".to_owned())
         .spawn(move || self.render_requests(&rx))
      {
         log::error!("desktop members: guild decoration worker failed: {err}");
         return false;
      }
      self.worker.set(tx).is_ok()
   }

   pub fn select(&self, guild: Option<u64>) {
      if self.rows.lock().is_ok_and(|mut rows| rows.select(guild)) && active() {
         Place::Members.redraw();
      }
   }

   pub fn clear_cache(&self) {
      if let Ok(mut rows) = self.rows.lock() {
         rows.labels.clear();
      }
   }

   pub fn redecorate(&self, user: Option<u64>) {
      if let Some(user) = user {
         if let Ok(mut rows) = self.rows.lock() {
            rows.labels.remove(user);
         }
      } else {
         self.clear_cache();
      }
      Place::Members.redraw();
   }

   pub fn published(&self, members: &[GuildMember]) {
      if self
         .rows
         .lock()
         .is_ok_and(|mut rows| rows.published(members))
      {
         Place::Members.redraw();
      }
   }

   pub(super) fn lookup(&self, row: Row, user: u64) -> Option<Vec<RenderedAccessory>> {
      if !active() {
         return None;
      }
      let tx = self.worker.get()?;
      self.rows.lock().ok()?.lookup(row, user, tx)
   }

   fn render_requests(&self, rx: &mpsc::Receiver<u64>) {
      while let Ok(first) = rx.recv() {
         let mut changed = false;
         for user in batch(first, rx) {
            let Some(render) = self.rows.lock().ok().and_then(|rows| rows.pending(user)) else {
               continue;
            };
            let items = phoenix_runtime::wasm_decorate_member(render.member, render.crown)
               .iter()
               .map(Label::new)
               .collect::<Vec<_>>();
            let visible = !items.is_empty();
            let published = self
               .rows
               .lock()
               .is_ok_and(|mut rows| rows.publish(render, items));
            changed |= visible && published;
         }
         if changed {
            Place::Members.redraw();
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use std::sync::mpsc;

   use phoenix_runtime::{
      GuildMember,
      OwnerCrown,
      Rendered,
      wasm::decorations::members::Published,
   };

   use super::{
      Label,
      Rows,
      merge,
   };
   use crate::members::{
      MIN_SNOWFLAKE,
      Row,
   };

   const ROW: Row = Row::Member(OwnerCrown::Unknown);

   const fn label(decorator: u64, priority: i32) -> Rendered {
      Rendered {
         priority,
         pieces: Vec::new(),
         tint: Some(17),
         decorator,
      }
   }

   #[test]
   fn a_published_label_replaces_only_what_its_decorator_drew() {
      let published = Published {
         labels:   vec![label(2, 0)],
         answered: vec![2, 5],
         complete: false,
      };
      let drawn = [(3, -1), (1, 0), (2, 7), (5, 0), (4, 1)]
         .map(|(decorator, priority)| Label::new(&label(decorator, priority)));
      let order = merge(&published, drawn.into())
         .iter()
         .map(|label| (label.decorator, label.item.priority))
         .collect::<Vec<_>>();
      assert_eq!(order, [(3, -1), (1, 0), (2, 0), (4, 1)]);
   }

   #[test]
   fn the_same_user_gets_fresh_labels_on_each_server() {
      let mut rows = Rows::new();
      let (tx, _rx) = mpsc::channel();
      let (a, b, user) = (MIN_SNOWFLAKE, MIN_SNOWFLAKE + 1, MIN_SNOWFLAKE + 2);
      rows.select(Some(a));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      let first = rows.pending(user).unwrap();
      assert_eq!(first.member.guild, a);
      assert!(!rows.select(Some(a)));
      assert_eq!(rows.pending(user), Some(first));
      rows.select(Some(b));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      let second = rows.pending(user).unwrap();
      assert_eq!(second.member.guild, b);
      assert!(!rows.publish(first, vec![]));
      assert!(rows.publish(second, vec![]));
      rows.select(Some(a));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      assert_eq!(rows.pending(user).unwrap().member.guild, a);
      assert!(!rows.publish(first, vec![]));
   }

   #[test]
   fn a_native_crown_change_invalidates_ready_and_pending_labels() {
      let mut rows = Rows::new();
      let (tx, rx) = mpsc::channel();
      let user = MIN_SNOWFLAKE + 1;
      let plain = Row::Member(OwnerCrown::Absent);
      let crowned = Row::Member(OwnerCrown::Drawn);
      rows.select(Some(MIN_SNOWFLAKE));
      assert!(rows.lookup(plain, user, &tx).is_none());
      let first = rows.pending(user).unwrap();
      assert_eq!(first.crown, OwnerCrown::Absent);
      assert!(rows.publish(first, vec![Label::new(&label(9, 0))]));
      assert!(rows.lookup(plain, user, &tx).is_some());
      assert!(rows.lookup(crowned, user, &tx).is_none());
      let second = rows.pending(user).unwrap();
      assert_eq!(second.crown, OwnerCrown::Drawn);
      assert!(rows.lookup(crowned, user, &tx).is_none());
      assert!(rows.lookup(plain, user, &tx).is_none());
      assert!(!rows.publish(second, vec![]));
      let third = rows.pending(user).unwrap();
      assert_eq!(third.crown, OwnerCrown::Absent);
      assert!(rows.publish(third, vec![]));
      assert_eq!(rx.try_iter().count(), 3);
   }

   #[test]
   fn a_new_label_outdates_what_was_drawn_before_it() {
      let mut rows = Rows::new();
      let (tx, rx) = mpsc::channel();
      let (guild, user) = (MIN_SNOWFLAKE, MIN_SNOWFLAKE + 2);
      let member = GuildMember { guild, user };
      rows.select(Some(guild));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      let first = rows.pending(user).unwrap();
      assert!(!rows.published(&[GuildMember {
         guild: guild + 1,
         user,
      }]));
      assert!(rows.published(&[GuildMember {
         guild,
         user: user + 1,
      }]));
      assert!(rows.publish(first, vec![Label::new(&label(9, 0))]));
      assert!(rows.lookup(ROW, user, &tx).is_some());
      assert!(rows.published(&[member]));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      let second = rows.pending(user).unwrap();
      // Nor may an answer still on its way take its place.
      assert!(rows.published(&[member]));
      assert!(!rows.publish(second, vec![Label::new(&label(9, 0))]));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      assert_eq!(rx.try_iter().count(), 3);
   }

   #[test]
   fn private_rows_and_home_never_request_or_reuse_guild_labels() {
      let mut rows = Rows::new();
      let (tx, rx) = mpsc::channel();
      let user = MIN_SNOWFLAKE + 1;
      assert!(rows.lookup(ROW, user, &tx).is_none());
      rows.select(Some(MIN_SNOWFLAKE));
      assert!(rows.lookup(Row::User, user, &tx).is_none());
      assert!(rx.try_recv().is_err());
      assert!(rows.lookup(ROW, user, &tx).is_none());
      assert_eq!(rx.try_recv().unwrap(), user);
      let render = rows.pending(user).unwrap();
      assert!(rows.publish(render, vec![Label::new(&label(9, 0))]));
      assert!(rows.lookup(ROW, user, &tx).is_some());
      assert!(rows.lookup(Row::User, user, &tx).is_none());
      rows.select(None);
      assert!(rows.lookup(ROW, user, &tx).is_none());
      rows.select(Some(0));
      assert!(rows.lookup(ROW, user, &tx).is_none());
      assert!(rx.try_recv().is_err());
   }
}
