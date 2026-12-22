//! The configuration tree ConfigService serves: what a caller may read and write of it, and what it owes the volume.
//!
//! AUTHORITY COMES FROM WHICH CONNECTION A REQUEST ARRIVED ON AND FROM NOTHING ELSE. A namespace with an owner is
//! written by that owner's connection alone, and a sealed connection writes nothing at all. Both are asked before
//! anything about the stored tree is, so a caller with no right to a key learns only that.
//!
//! AND AN EDIT IS THE WHOLE TREE WRITTEN BACK, so none is taken while what is stored is unknown. A service that could
//! not read its file and accepted `system.name = x` would replace every stored device policy with the defaults.

use crate::config_tree::{self, DEVICE_POLICY_PREFIX, Load, Read, Reload, SERVICE_RESTART_PREFIX};
use alloc::string::String;
use alloc::vec::Vec;
use base_proto::generated::liber::base::v1::Error;

/// What writing the tree came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Written {
	Stored,
	/// The volume has what it had before.
	Refused,
	/// The write was delivered and nothing says which tree the volume has now.
	Uncertain,
}

/// Where the tree is kept.
pub trait Volume {
	fn read(&mut self) -> Read;
	fn write(&mut self, bytes: &[u8]) -> Written;
}

/// The namespaces that answer only to their owner's connection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Namespace {
	DevicePolicy,
	/// How failed services and drivers are started again, and the count of unhealthy boots beside it.
	ServiceRestart,
}

impl Namespace {
	fn of(key: &str) -> Option<Namespace> {
		if key.starts_with(DEVICE_POLICY_PREFIX) { Some(Namespace::DevicePolicy) } else { key.starts_with(SERVICE_RESTART_PREFIX).then_some(Namespace::ServiceRestart) }
	}
}

/// Who is asking: the connection the request arrived on, and the namespace it owns if it owns one.
#[derive(Clone, Copy)]
pub struct Caller {
	pub connection: u64,
	pub owns: Option<Namespace>,
}

/// The tree.
pub struct Store<V> {
	entries: Vec<(String, String)>,
	defaults: Vec<(String, String)>,
	// NONE IS A TREE KEPT IN MEMORY BY DESIGN, which is what a fixture with no volume asks for. A volume that was
	// promised and did not arrive is not that: it is a volume that cannot be read.
	volume: Option<V>,
	load: Load,
	reload: Reload,
	sealed: Vec<u64>,
}

impl<V: Volume> Store<V> {
	/// The stored tree over `defaults`: a stored value wins over its default, a stored key with no default is kept, and
	/// a default this build added appears.
	pub fn load(defaults: Vec<(String, String)>, volume: Option<V>, now: u64) -> Store<V> {
		let mut store = Store { entries: defaults.clone(), defaults, volume, load: Load::Settled, reload: Reload::new(), sealed: Vec::new() };
		store.read(now);
		store
	}

	/// Whether what is stored is known.
	pub fn is_settled(&self) -> bool {
		self.load == Load::Settled
	}

	/// TRY AGAIN TO LEARN WHAT IS STORED, if it is not known and the last attempt is far enough behind. Asked at every
	/// request, because a request is the only thing that needs the answer. Says whether it was learnt here.
	pub fn refresh(&mut self, now: u64) -> bool {
		if self.is_settled() || !self.reload.is_due(now) {
			return false;
		}
		self.read(now);
		self.is_settled()
	}

	// THE RECORDS GO IN TOGETHER, over fresh defaults. Laying them over what is held would leave a key the stored tree
	// does not have, taken from a fallback, looking like a stored one. Connections and their seals are not the tree's
	// and are untouched.
	fn read(&mut self, now: u64) {
		let Some(volume) = self.volume.as_mut() else { return };
		let read = volume.read();
		self.load = Load::of(&read);
		if self.is_settled() {
			self.reload.settled();
		} else {
			self.reload.failed(now);
		}
		let stored = match read {
			Read::Tree(tree) => tree.entries,
			Read::Absent => Vec::new(),
			// NOTHING WAS LEARNT, so what is held is still the best there is for the reads that take a fallback.
			Read::Unreadable => return,
		};
		self.entries = self.defaults.clone();
		for (key, value) in stored {
			config_tree::install(&mut self.entries, key, value);
		}
	}

	pub fn get(&self, key: &str) -> Result<&str, Error> {
		self.load.admits_read(key)?;
		self.entries.iter().find(|(held, _)| held == key).map(|(_, value)| value.as_str()).ok_or(Error::NotFound)
	}

	/// Every entry, or why they are not known.
	pub fn list(&self) -> Result<impl ExactSizeIterator<Item = (&str, &str)>, Error> {
		self.load.admits_whole()?;
		Ok(self.entries.iter().map(|(key, value)| (key.as_str(), value.as_str())))
	}

	pub fn set(&mut self, caller: Caller, key: String, value: String, now: u64) -> Result<(), Error> {
		if Namespace::of(&key).is_some_and(|namespace| caller.owns != Some(namespace)) || self.is_sealed(caller.connection) {
			return Err(Error::Denied);
		}
		self.load.admits_whole()?;
		let before = self.entries.clone();
		config_tree::install(&mut self.entries, key, value);
		self.persist(before, now)
	}

	/// Delete one key, and only one in a namespace the caller owns.
	///
	/// AN `enable` IS THE REMOVAL OF A DISABLE, not a third stored state, so a device that was never disabled and one
	/// that was enabled again are the same device. A general delete would be a far wider authority than that needs, and
	/// `set ""` meaning absent would make an empty string a state nobody declared.
	pub fn remove(&mut self, caller: Caller, key: &str, now: u64) -> Result<(), Error> {
		if Namespace::of(key).is_none_or(|namespace| caller.owns != Some(namespace)) || self.is_sealed(caller.connection) {
			return Err(Error::Denied);
		}
		self.load.admits_whole()?;
		// A KEY THAT WAS NOT THERE IS NOT AN ERROR: the caller asks for a state, and it is already the one there is.
		if !self.entries.iter().any(|(held, _)| held == key) {
			return Ok(());
		}
		let before = self.entries.clone();
		self.entries.retain(|(held, _)| held != key);
		self.persist(before, now)
	}

	/// Take the right to write from `connection`, for good: a connection its holder could unseal would be a promise
	/// rather than a restriction.
	pub fn seal(&mut self, connection: u64) -> Result<(), Error> {
		if connection == 0 {
			return Err(Error::Denied);
		}
		if !self.sealed.contains(&connection) {
			self.sealed.push(connection);
		}
		Ok(())
	}

	fn is_sealed(&self, connection: u64) -> bool {
		connection != 0 && self.sealed.contains(&connection)
	}

	// Write the edited tree through, or put `before` back and say so.
	//
	// AN EDIT THAT WAS NOT WRITTEN LEAVES THE TREE AS IT FOUND IT. DeviceManager withholds the live effect of a policy
	// it is told was not stored, so a refused value still served from here would be read back by the next manager and
	// applied to the device its operator was told had been left alone.
	fn persist(&mut self, before: Vec<(String, String)>, now: u64) -> Result<(), Error> {
		let Some(volume) = self.volume.as_mut() else { return Ok(()) };
		let bytes = config_tree::encode(self.entries.iter().map(|(key, value)| (key.as_str(), value.as_str())));
		match volume.write(&bytes) {
			Written::Stored => return Ok(()),
			Written::Refused => {
				self.entries = before;
				return Err(Error::Io);
			}
			Written::Uncertain => self.entries = before,
		}
		// EITHER TREE MAY BE THE STORED ONE, so neither is served as it and nothing is written over it until the volume
		// has been read again.
		self.load = Load::Unresolved(Error::Again);
		self.reload.failed(now);
		Err(Error::CommitUncertain)
	}
}

#[cfg(test)]
mod tests;
