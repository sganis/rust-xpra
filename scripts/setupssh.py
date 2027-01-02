# scripts/setupssh.py
'''Set up ssh key login to a Linux host from MS Windows: setupssh [user@]host [--jump [user@]host[:port]]

Standard library only, with the ssh and ssh-keygen on the PATH.

1. The local key, %USERPROFILE%\\.ssh\\id_rsa: created when missing; its ACL restricted to
   the user (ssh refuses a key others can read), its .pub always derived from it.
2. The jump host, when given, gets the key first: the hop logs in with it.
3. On each machine: key login tested; when refused, the public key installed with the
   password (ssh asks for it, once per machine that does not share the home), the
   home, ~/.ssh and authorized_keys checked and fixed, then key login tested again.
'''
import argparse
import csv
import datetime
import getpass
import os
import shlex
import shutil
import subprocess
import sys
import time
from collections import namedtuple

KEY = os.path.join(os.environ.get('USERPROFILE') or os.path.expanduser('~'), '.ssh', 'id_rsa')
MARK = 'setupssh-ok'
# The SSSD cache serves a stale key set for a while after a change
VERIFY_BACKOFF = (0, 5, 15)
# Everyone, Authenticated Users, Users: never on a private key
BROAD_SIDS = ('*S-1-1-0', '*S-1-5-11', '*S-1-5-32-545')

Host = namedtuple('Host', 'user host port')


class SetupError(Exception):
	pass


class Unreachable(SetupError):
	pass


# What ssh says, by cause; the first match wins.
PROBLEMS = (
	('hostkey', ('REMOTE HOST IDENTIFICATION HAS CHANGED', 'Host key verification failed')),
	('keyfile', ('UNPROTECTED PRIVATE KEY FILE', 'Bad permissions', 'Load key', 'invalid format')),
	('algorithm', ('no matching',)),
	('denied', ('Permission denied', 'Too many authentication failures', 'Authentication failed')),
	('resolve', ('Could not resolve hostname', 'Name or service not known', 'No such host is known',
		'Temporary failure in name resolution')),
	('unreachable', ('timed out', 'Connection refused', 'No route to host', 'Network is unreachable',
		'Connection reset', 'Connection closed', 'kex_exchange_identification', 'open failed')),
)


def classify(stderr):
	text = stderr.lower()
	for kind, needles in PROBLEMS:
		if any(n.lower() in text for n in needles):
			return kind
	return 'unknown'


def parse_host(text, default_user):
	'''[user@]host[:port]'''
	user, _, host = text.strip().rpartition('@')
	host, _, port = host.partition(':')
	return Host((user or default_user).lower(), host, port or '22')


def label(target):
	return f'{target.user}@{target.host}' + ('' if target.port == '22' else f':{target.port}')


def ask(prompt, default):
	answer = input(prompt).strip().lower()
	return default if not answer else answer.startswith('y')


def run(args, **kw):
	return subprocess.run(args, stdin=kw.pop('stdin', subprocess.DEVNULL), capture_output=True,
		text=True, errors='replace', **kw)


def find_tool(name):
	path = shutil.which(name)
	if not path:
		raise SetupError(f'{name} is not in PATH')
	return path


# --- the local key ------------------------------------------------------------------

def restrict_acl(path):
	'''Only the user: ssh refuses a private key anyone else can read.'''
	sid = ''
	out = run(['whoami', '/user', '/fo', 'csv', '/nh']).stdout
	for row in csv.reader(out.splitlines()):
		sid = row[-1] if row else ''
	if not sid.startswith('S-1-'):
		print(f'warning: cannot tell your Windows account, permissions of {path} left as they are')
		return
	run(['icacls', path, '/inheritance:r', '/grant:r', f'*{sid}:F'])
	run(['icacls', path, '/remove:g'] + list(BROAD_SIDS))
	run(['icacls', path, '/setowner', f'*{sid}'])


def derive_public(keygen):
	'''The public key of KEY, written to KEY.pub so the pair always matches; '' if unreadable.'''
	r = run([keygen, '-y', '-P', '', '-f', KEY])
	line = r.stdout.strip()
	if r.returncode != 0 or not line.startswith(('ssh-', 'ecdsa-')):
		return ''
	with open(KEY + '.pub', 'w', newline='\n') as w:
		w.write(line + '\n')
	return line


def backup(path):
	if os.path.exists(path):
		stamp = datetime.datetime.now().strftime('%Y%m%d%H%M%S')
		os.replace(path, f'{path}.{stamp}.bak')
		print(f'  kept the old one as {path}.{stamp}.bak')


def ensure_key(keygen):
	os.makedirs(os.path.dirname(KEY), exist_ok=True)
	if os.path.exists(KEY):
		restrict_acl(KEY)
		pub = derive_public(keygen)
		if pub:
			print(f'Key: {KEY}')
			return pub
		print(f'{KEY} has a passphrase or is not a valid key: one without a passphrase is needed.')
		if not ask('Create a new key (the old one is kept as .bak)? [Y/n] ', True):
			raise SetupError('no usable key')
		backup(KEY)
		backup(KEY + '.pub')
	elif os.path.exists(KEY + '.pub'):
		os.remove(KEY + '.pub')   # without its private key it is of no use

	print(f'Creating the key {KEY}...')
	# rsa in PEM: the format that every ssh client reads
	r = run([keygen, '-q', '-t', 'rsa', '-b', '4096', '-m', 'PEM', '-N', '', '-f', KEY])
	if r.returncode != 0:
		raise SetupError(f'ssh-keygen failed: {r.stderr.strip()}')
	restrict_acl(KEY)
	pub = derive_public(keygen)
	if not pub:
		raise SetupError(f'ssh-keygen created {KEY} but cannot read it back')
	return pub


# --- ssh ----------------------------------------------------------------------------

def ssh_options(ssh, target, jump):
	opts = ['-p', target.port, '-o', 'StrictHostKeyChecking=accept-new', '-o', 'ConnectTimeout=15']
	if jump:
		# an ssh of its own with the key
		opts += ['-o', f'ProxyCommand="{ssh}" -i "{KEY}" -o IdentitiesOnly=yes -o BatchMode=yes'
			f' -o StrictHostKeyChecking=accept-new -o ConnectTimeout=15 -p {jump.port}'
			f' -W %h:%p {jump.user}@{jump.host}']
	return opts


def try_key(ssh, target, jump):
	'''(ok, what ssh said): key login with exactly KEY, never a password.'''
	args = [ssh] + ssh_options(ssh, target, jump) + ['-i', KEY, '-o', 'IdentitiesOnly=yes',
		'-o', 'PreferredAuthentications=publickey', '-o', 'BatchMode=yes',
		f'{target.user}@{target.host}', 'echo', MARK]
	try:
		r = run(args, timeout=90)
	except subprocess.TimeoutExpired:
		return False, 'ssh timed out'
	return MARK in r.stdout, r.stderr.strip()


def remote_script(pub):
	'''Run by sh on the node: whatever the login shell is (bash, tcsh...).'''
	blob = ' '.join(pub.split()[:2])
	return f'''key={shlex.quote(pub)}
blob={shlex.quote(blob)}
cd || {{ echo "ERROR: cannot enter your home directory" >&2; exit 1; }}
umask 077
rc=0
mode() {{ ls -ld "$1" | cut -c1-10; }}
# sshd (StrictModes) ignores authorized_keys when the home, ~/.ssh or the file
# is writable by anyone else, or owned by anyone else.
if [ ! -O . ]; then
	echo "ERROR: your home directory $HOME belongs to $(ls -ld . | awk '{{print $3}}'), so sshd refuses the key." >&2
	echo "       Ask the system administrators to give it back to you." >&2
	rc=1
fi
m=$(mode .)
case $m in
?????w????|????????w?)
	echo "WARNING: your home directory $HOME is $m: writable by its group or by others."
	echo "         sshd ignores ~/.ssh/authorized_keys in a home like that: key login cannot work."
	if chmod go-w . 2>/dev/null; then
		echo "         Fixed with chmod go-w: it is now $(mode .). If anything makes it writable again, key login stops."
	else
		echo "ERROR: cannot change it. Ask the system administrators to run: chmod go-w $HOME" >&2
		rc=1
	fi;;
esac
if [ -e .ssh ] && [ ! -d .ssh ]; then echo "ERROR: ~/.ssh is not a directory" >&2; exit 1; fi
mkdir -p .ssh || exit 1
[ -O .ssh ] || {{ echo "ERROR: ~/.ssh belongs to someone else: ask the system administrators" >&2; rc=1; }}
chmod 700 .ssh 2>/dev/null
f=.ssh/authorized_keys
touch $f || exit 1
[ -O $f ] || {{ echo "ERROR: ~/.ssh/authorized_keys belongs to someone else: ask the system administrators" >&2; rc=1; }}
chmod 600 $f 2>/dev/null
if grep -v '^[[:space:]]*#' $f | grep -qF "$blob"; then
	echo "The key is already in ~/.ssh/authorized_keys."
else
	# a last line with no newline would swallow the key
	if [ -s $f ] && [ -n "$(tail -c 1 $f)" ]; then echo >> $f; fi
	echo "$key" >> $f || exit 1
	echo "Added the key to ~/.ssh/authorized_keys."
fi
command -v restorecon >/dev/null 2>&1 && restorecon -R .ssh 2>/dev/null
echo "Permissions: home $(mode .), ~/.ssh $(mode .ssh), authorized_keys $(mode $f)"
exit $rc
'''


def install_key(ssh, target, jump, pub):
	print(f'\nInstalling the public key on {target.host}. Enter the password of {target.user} when asked.')
	args = [ssh] + ssh_options(ssh, target, jump) + ['-o', 'PubkeyAuthentication=no',
		f'{target.user}@{target.host}', 'sh -s']
	# bytes: in text mode Windows would turn every \n into \r\n, and sh would choke on them
	r = subprocess.run(args, input=remote_script(pub).encode())
	if r.returncode == 255:
		raise SetupError(f'could not log in to {label(target)} with the password (see above)')
	return r.returncode == 0


def failure(kind, err, target, jump):
	via = f' (through {jump.host})' if jump else ''
	said = err.splitlines()[-1] if err else 'nothing'
	if kind == 'resolve':
		where = f'the jump host {jump.host} does not know' if jump else 'this PC does not know'
		return SetupError(f'{where} the node {target.host}: check its name. ssh said: {said}')
	if kind == 'unreachable':
		return Unreachable(f'cannot connect to {target.host} port {target.port}{via}. ssh said: {said}')
	if kind == 'keyfile':
		return SetupError(f'ssh refuses to use {KEY}. ssh said: {err}')
	if kind == 'algorithm':
		return SetupError(f'{target.host} and this ssh have no algorithm in common. ssh said: {said}')
	return SetupError(f'key login to {label(target)}{via} failed. ssh said: {err or "nothing"}')


def setup_host(ssh, keygen, target, jump, pub):
	'''Key login to target, through jump when given; the key installed if refused.'''
	via = f' through {jump.host}' if jump else ''
	print(f'\nTesting key login to {label(target)}{via}...')
	ok, err = try_key(ssh, target, jump)
	kind = '' if ok else classify(err)
	if kind == 'hostkey':
		print(err)
		print(f'\nThe host key of {target.host} is not the one this PC knew. That is expected after'
			' the machine was reinstalled; otherwise tell the system administrators before going on.')
		if not ask('Forget the old host key and go on? [y/N] ', False):
			raise SetupError(f'host key of {target.host} changed')
		known = target.host if target.port == '22' else f'[{target.host}]:{target.port}'
		run([keygen, '-R', known])
		ok, err = try_key(ssh, target, jump)
		kind = '' if ok else classify(err)
	if ok:
		print('Key login works.')
		return
	if kind != 'denied':
		raise failure(kind, err, target, jump)

	print('The key is not accepted yet.')
	script_ok = install_key(ssh, target, jump, pub)
	for wait in VERIFY_BACKOFF:
		time.sleep(wait)
		ok, err = try_key(ssh, target, jump)
		if ok:
			print('Key login works.')
			return
	if not script_ok:
		raise SetupError(f'key login to {target.host} cannot work until the errors above are fixed')
	raise SetupError(f'the key is in ~/.ssh/authorized_keys on {target.host}, but it still refuses it.\n'
		'  The usual causes: a home, ~/.ssh or authorized_keys others can write to (see above);'
		' a cluster that reads keys from IPA/LDAP instead of authorized_keys; or key login'
		' disabled for your account. Send this output to the system administrators.\n'
		f'  ssh said: {err}')


def main(argv=None):
	parser = argparse.ArgumentParser(prog='setupssh', description='Set up ssh key login to a Linux node.')
	parser.add_argument('node', nargs='?', help='[user@]node[:port], asked for when not given')
	parser.add_argument('--jump', help='[user@]host[:port] of the jump host')
	args = parser.parse_args(argv)
	sys.stdout.reconfigure(line_buffering=True)   # in order with what ssh prints
	try:
		node = args.node or ''
		while not node.strip():
			node = input('Linux node: ')
		target = parse_host(node, os.environ.get('USERNAME') or getpass.getuser())
		ssh, keygen = find_tool('ssh'), find_tool('ssh-keygen')
		pub = ensure_key(keygen)
		jump = parse_host(args.jump, target.user) if args.jump else None
		if jump:
			setup_host(ssh, keygen, jump, None, pub)
		try:
			setup_host(ssh, keygen, target, jump, pub)
		except Unreachable as ex:
			hint = '' if jump else ('\nIf the node is only reachable through a jump host:'
				f' setupssh {node.strip()} --jump <host>')
			raise SetupError(f'{ex}{hint}')

		via = f' (through {jump.host})' if jump else ''
		print(f'\nDone: ssh key login to {label(target)}{via} works.')
		return 0
	except SetupError as ex:
		print(f'\nERROR: {ex}', file=sys.stderr)
		return 1
	except (KeyboardInterrupt, EOFError):
		print('\nCancelled.', file=sys.stderr)
		return 1


if __name__ == '__main__':
	sys.exit(main())
