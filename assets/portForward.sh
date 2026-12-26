# Connects stdin and stdout to a port. Runs in the container, with what is available there.
# First comes a line with the host and the port, so this can be started before it is needed.
# When the port is closed, it has to end, as closing stdout is not enough for `docker exec`.
echo "$$" >&2
read -r host port || exit 0
hosts=$host
[ "$host" != localhost ] || hosts="127.0.0.1 ::1"
has() { command -v "$1" >/dev/null 2>&1; }

if has perl && perl -e 'use IO::Socket::INET' 2>/dev/null; then
	exec perl -e '
		my ($port, @hosts) = @ARGV;
		my ($s, $b);
		for my $host (@hosts) {
			for my $class ("IO::Socket::IP", "IO::Socket::INET") {
				$s ||= eval "require $class" && $class->new(PeerAddr => $host, PeerPort => $port, Proto => "tcp");
			}
		}
		$s or die "Cannot connect to @hosts port $port: $!\n";
		sub copy {
			my ($from, $to) = @_;
			while (sysread($from, $b, 65536)) {
				for (my $i = 0; $i < length $b;) {
					my $n = syswrite($to, $b, length($b) - $i, $i) or return;
					$i += $n;
				}
			}
		}
		my $main = $$;
		my $child = fork;
		if (!$child) { copy($s, *STDOUT); kill "KILL", $main; exit }
		$SIG{PIPE} = "IGNORE";
		copy(*STDIN, $s);
		shutdown($s, 1);
		waitpid $child, 0;
	' "$port" $hosts
elif has python3; then
	exec python3 -c '
import os, socket, sys, threading
connection = None
for host in sys.argv[2:]:
    try:
        connection = connection or socket.create_connection((host, int(sys.argv[1])))
    except OSError as e:
        error = e
if not connection:
    sys.exit("Cannot connect to %s port %s: %s" % (" ".join(sys.argv[2:]), sys.argv[1], error))
def send():
    try:
        while True:
            data = os.read(0, 65536)
            if not data:
                break
            connection.sendall(data)
        connection.shutdown(socket.SHUT_WR)
    except OSError:
        pass
threading.Thread(target=send, daemon=True).start()
try:
    while True:
        data = connection.recv(65536)
        if not data:
            break
        while data:
            data = data[os.write(1, data):]
except OSError:
    pass
os._exit(0)
' "$port" $hosts
elif has node; then
	exec node -e '
		const [port, ...hosts] = process.argv.slice(1);
		const connect = () => {
			const host = hosts.shift();
			let connected = false;
			const s = require("net").connect({ host, port: +port, allowHalfOpen: true }, () => {
				connected = true;
				process.stdin.pipe(s);
				s.on("data", d => process.stdout.write(d) || (s.pause(), process.stdout.once("drain", () => s.resume())));
			});
			s.on("end", () => process.stdout.write("", () => process.exit()));
			s.on("error", e => {
				if (!connected && hosts.length) return connect();
				console.error(`Cannot connect to ${host} port ${port}: ${e.message}`);
				process.exit(1);
			});
		};
		connect();
	' "$port" $hosts
elif has socat; then
	for host in $hosts; do
		case $host in *:*) host="[$host]" ;; esac
		socat -t 1 - "TCP:$host:$port" && exit
	done
else
	# Runs in a shell where 0 and 1 are the connection, 8 and 9 the original stdin and stdout.
	# It can't close only one direction, so what still runs ends some time after stdin.
	# Not `cat`: what BusyBox' copies with sendfile only arrives once there is more.
	copy='{ dd bs=64k <&8; sleep 30; kill -9 0; } 2>/dev/null & dd bs=64k >&9 2>/dev/null; kill -9 0'
	exec 8<&0 9>&1 # `nc` uses the first ones itself.
	if has nc && nc --help 2>&1 | grep -q -e '-e PROG'; then # BusyBox, for example of Alpine.
		for host in $hosts; do nc "$host" "$port" -e /bin/sh -c "$copy" && exit; done
	elif has bash; then
		for host in $hosts; do
			bash -c '{ exec <>"/dev/tcp/$1/$2" >&0; } 2>/dev/null && eval "$3"' bash "$host" "$port" "$copy" && exit
		done
	else
		echo "Forwarding ports needs one of these in the container: perl, python3, node, socat, bash, BusyBox" >&2
		exit 127
	fi
fi
echo "Cannot connect to $hosts port $port" >&2
exit 1
