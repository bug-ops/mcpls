# Script-driven fake language server: replies come from <dir>/script.json and
# every received message is appended to <dir>/received.jsonl.
use strict;
use warnings;
use IO::Handle;
use JSON::PP;

my ($dir) = @ARGV;
my $json = JSON::PP->new->utf8->canonical->allow_nonref;
binmode STDIN;
binmode STDOUT;

my $script = do {
    open my $file, '<', "$dir/script.json" or die "script: $!";
    local $/;
    $json->decode(<$file>);
};
my %seen;

sub send_message {
    my ($message, $uri) = @_;
    my $body = $json->encode($message);
    $body =~ s/\$DOC/$uri/g;
    $body =~ s/\$ROOT/$script->{root}/g;
    syswrite(STDOUT, 'Content-Length: ' . length($body) . "\r\n\r\n" . $body);
}

sub read_message {
    my $length;
    while (1) {
        my $line = <STDIN>;
        return undef unless defined $line;
        last if $line =~ /^\r?\n$/;
        $length = $1 if $line =~ /^Content-Length:\s*(\d+)/i;
    }
    return undef unless defined $length;
    my $body = '';
    while (length($body) < $length) {
        my $got = read(STDIN, $body, $length - length($body), length($body));
        return undef unless $got;
    }
    return $json->decode($body);
}

sub notify {
    my ($messages, $uri) = @_;
    send_message({ jsonrpc => '2.0', %$_ }, $uri) for @{ $messages // [] };
}

open my $log, '>>', "$dir/received.jsonl" or die "log: $!";
$log->autoflush(1);

while (defined(my $message = read_message())) {
    print $log $json->encode($message), "\n";
    my $method = $message->{method} // next;
    my $id = $message->{id};
    my $params = $message->{params};
    my $uri = ref $params eq 'HASH' && ref $params->{textDocument} eq 'HASH'
        ? $params->{textDocument}{uri} // ''
        : '';
    exit 0 if $method eq 'exit';
    if (!defined $id) {
        notify($script->{on}{$method}, $uri);
        next;
    }
    if ($method eq 'initialize') {
        send_message({ jsonrpc => '2.0', id => $id,
            result => { capabilities => $script->{capabilities} } }, $uri);
        next;
    }
    my $steps = $script->{replies}{$method} // [ { result => undef } ];
    my $index = $seen{$method}++;
    $index = $#$steps if $index > $#$steps;
    my $step = $steps->[$index];
    notify($step->{before}, $uri);
    my %reply = (jsonrpc => '2.0', id => $id);
    if ($step->{error}) {
        $reply{error} = $step->{error};
    } else {
        $reply{result} = $step->{result};
    }
    send_message(\%reply, $uri);
    notify($step->{after}, $uri);
}
