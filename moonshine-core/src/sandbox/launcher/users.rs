//! The user's name in a profile, which cannot ask systemd for it (see `SYSTEMD` in `sandbox/view.rs`).

use std::ffi::CStr;
use std::io::{Seek, Write};
use std::os::fd::OwnedFd;

/// What a profile gets in the place of [`mounts::USERS`](super::mounts::USERS) when its user is not in
/// there, but in systemd-homed or a directory service: the same with a line for them. `None` when it has
/// them, as on most PCs.
pub(super) fn with_own_user() -> Option<Vec<u8>> {
	let users = std::fs::read(super::mounts::USERS).ok()?;
	if has(&users, crate::runtime::uid()) {
		return None;
	}
	let line = crate::runtime::account(line).flatten();
	if line.is_none() {
		tracing::warn!("Cannot look up Pyroshine's user, so applications in the profile do not know its name.");
	}
	Some(add(users, &line?))
}

fn has(users: &[u8], uid: u32) -> bool {
	let uid = uid.to_string();
	users
		.split(|byte| *byte == b'\n')
		.any(|line| line.split(|byte| *byte == b':').nth(2) == Some(uid.as_bytes()))
}

fn add(mut users: Vec<u8>, line: &[u8]) -> Vec<u8> {
	if users.last().is_some_and(|last| *last != b'\n') {
		users.push(b'\n');
	}
	users.extend(line);
	users.push(b'\n');
	users
}

/// The user's line, whatever NSS gives as the password: some directory services give its hash.
fn line(user: &libc::passwd) -> Option<Vec<u8>> {
	let text = |field: *const libc::c_char| {
		if field.is_null() {
			return Some(&[][..]);
		}
		// SAFETY: a field of a record from NSS is a C string.
		let text = unsafe { CStr::from_ptr(field) }.to_bytes();
		(!text.iter().any(|byte| matches!(byte, b':' | b'\n'))).then_some(text)
	};
	let name = text(user.pw_name).filter(|name| !name.is_empty())?;
	let (uid, gid) = (user.pw_uid.to_string(), user.pw_gid.to_string());
	let fields = [
		name,
		b"x",
		uid.as_bytes(),
		gid.as_bytes(),
		text(user.pw_gecos)?,
		text(user.pw_dir)?,
		text(user.pw_shell)?,
	];
	Some(fields.join(&b':'))
}

/// `data` for bwrap to read. Not a pipe, which holds 64 KiB only.
pub(super) fn file_with(data: &[u8]) -> Result<OwnedFd, String> {
	let file = rustix::fs::memfd_create("pyroshine-users", rustix::fs::MemfdFlags::CLOEXEC).map_err(Into::into);
	file.map(std::fs::File::from)
		.and_then(|mut file| {
			file.write_all(data)?;
			file.rewind()?;
			Ok(file.into())
		})
		.map_err(|e: std::io::Error| format!("Cannot write the list of users: {e}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_user_that_the_file_lacks_gets_a_line() {
		let users = b"root:x:0:0::/root:/bin/sh\nalex:x:1000:1000:Alex:/home/alex:/bin/sh";
		assert!(has(users, 1000) && has(users, 0));
		// Neither a part of a number nor a group's.
		assert!(!has(users, 100) && !has(b"sam:x:1001:1002::/home/sam:/bin/sh\n", 1002));
		assert_eq!(
			add(users.to_vec(), b"sam:x:1001:1001::/home/sam:/bin/sh"),
			[&users[..], b"\nsam:x:1001:1001::/home/sam:/bin/sh\n"].concat()
		);
	}

	#[test]
	fn a_line_has_no_password_and_no_field_too_many() {
		let user = |name: &'static CStr, comment: *mut libc::c_char| libc::passwd {
			pw_name: name.as_ptr().cast_mut(),
			pw_passwd: c"made-up-hash".as_ptr().cast_mut(),
			pw_uid: 1001,
			pw_gid: 1002,
			pw_gecos: comment,
			pw_dir: c"/home/sam".as_ptr().cast_mut(),
			pw_shell: c"/bin/sh".as_ptr().cast_mut(),
		};
		let sam = line(&user(c"sam", std::ptr::null_mut())).unwrap();
		assert_eq!(sam, b"sam:x:1001:1002::/home/sam:/bin/sh");
		assert_eq!(line(&user(c"", std::ptr::null_mut())), None);
		assert_eq!(line(&user(c"sam", c"a:b".as_ptr().cast_mut())), None);
	}

	#[test]
	fn a_long_list_can_be_read() {
		use std::io::Read;
		let users = vec![b'a'; 200_000];
		let mut read = Vec::new();
		std::fs::File::from(file_with(&users).unwrap())
			.read_to_end(&mut read)
			.unwrap();
		assert_eq!(read, users);
	}
}
