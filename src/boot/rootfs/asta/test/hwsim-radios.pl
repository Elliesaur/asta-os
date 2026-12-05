#!/usr/bin/perl
# Test helper: create N simulated Wi-Fi radios (mac80211_hwsim) over generic
# netlink. The kernel starts with none (mac80211_hwsim.radios=0), so normal
# boots never show fake Wi-Fi. Usage: hwsim-radios.pl N
use strict;
use warnings;
use Socket;

my $count = shift // 2;
socket(my $s, 16, SOCK_RAW, 16) or die "netlink socket: $!";   # PF_NETLINK, NETLINK_GENERIC
bind($s, pack("S S L L", 16, 0, 0, 0)) or die "bind: $!";
my $seq = 1;

sub attr { my ($type, $data) = @_; my $len = 4 + length $data; my $a = pack("S S", $len, $type) . $data; $a .= "\0" x ((4 - $len % 4) % 4); $a }
sub request {
    my ($family, $cmd, $payload) = @_;
    my $body = pack("C C S", $cmd, 1, 0) . $payload;
    my $msg = pack("L S S L L", 16 + length $body, $family, 0x1 | 0x4, $seq++, 0) . $body;   # NLM_F_REQUEST | NLM_F_ACK
    send($s, $msg, 0) or die "send: $!";
    my $reply = '';
    recv($s, $reply, 65536, 0) // die "recv: $!";
    return $reply;
}

# The hwsim family's id, from the generic netlink controller (id 0x10).
my $reply = request(0x10, 3, attr(2, "MAC80211_HWSIM\0"));        # CTRL_CMD_GETFAMILY, CTRL_ATTR_FAMILY_NAME
my ($len, $type) = unpack("L S", $reply);
die "no hwsim family (is mac80211_hwsim built in?)\n" if $type == 2 && unpack("x16 l", $reply) != 0;
my $off = 20;
my $family;
while ($off + 4 <= length $reply) {
    my ($alen, $atype) = unpack("x$off S S", $reply);
    last if $alen < 4;
    $family = unpack("x" . ($off + 4) . " S", $reply) if $atype == 1;   # CTRL_ATTR_FAMILY_ID
    $off += ($alen + 3) & ~3;
}
die "no hwsim family id\n" unless defined $family;
for (1 .. $count) {
    my $r = request($family, 4, "");                                   # HWSIM_CMD_NEW_RADIO
    my ($l, $t) = unpack("L S", $r);
    die "creating a radio failed\n" if $t == 2 && unpack("x16 l", $r) < 0;
}
print "created $count radios\n";
