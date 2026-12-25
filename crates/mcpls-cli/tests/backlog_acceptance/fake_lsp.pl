# Script-driven fake language server: replies come from <dir>/script.json and
# every received message is appended to <dir>/received.jsonl.
use strict;
use warnings;
use IO::Handle;
use JSON::PP;
use POSIX ();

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
$SIG{CHLD} = 'IGNORE' unless $^O eq 'MSWin32';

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

open my $log, '>>', "$dir/received.jsonl" or die "log: $!";
$log->autoflush(1);

# A message with `after_ms` is sent later by a child, without blocking reads;
# the child first logs {"sent": <method>} so tests can order requests against it.
sub notify {
    my ($messages, $uri) = @_;
    for my $message (@{ $messages // [] }) {
        my %copy = %$message;
        my $delay = delete $copy{after_ms};
        if (defined $delay) {
            next if fork;
            select(undef, undef, undef, $delay / 1000);
            print $log $json->encode({ sent => $copy{method} }), "\n";
            send_message({ jsonrpc => '2.0', %copy }, $uri);
            # A child forked on Windows is a thread, and `_exit` would end the whole process.
            $^O eq 'MSWin32' ? exit(0) : POSIX::_exit(0);
        }
        send_message({ jsonrpc => '2.0', %copy }, $uri);
    }
}

# `lookup` answers by "method|file:line:character|includeDeclaration"; with
# `barrier`, those replies are held until that many requests are pending.
my @held;

sub lookup_key {
    my ($method, $params, $uri) = @_;
    return undef unless ref $params eq 'HASH' && ref $params->{position} eq 'HASH';
    my ($file) = $uri =~ m{([^/]+)$};
    my $include = ref $params->{context} eq 'HASH' && exists $params->{context}{includeDeclaration}
        ? ($params->{context}{includeDeclaration} ? 'true' : 'false')
        : '';
    return join '|', $method,
        join(':', $file // '', $params->{position}{line}, $params->{position}{character}), $include;
}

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
        if ($script->{fail_first_initialize} && !-e "$dir/failed") {
            open my $flag, '>', "$dir/failed" or die "flag: $!";
            exit 1;
        }
        select(undef, undef, undef, ($script->{initialize_delay_ms} // 0) / 1000);
        my %result = (capabilities => $script->{capabilities});
        $result{serverInfo} = $script->{server_info} if $script->{server_info};
        send_message({ jsonrpc => '2.0', id => $id, result => \%result }, $uri);
        next;
    }
    my $key = lookup_key($method, $params, $uri);
    if (defined $key && exists $script->{lookup}{$key}) {
        my $answer = $script->{lookup}{$key};
        push @held, [ { jsonrpc => '2.0', id => $id, %$answer }, $uri ];
        if (@held >= ($script->{barrier} // 1)) {
            send_message(@$_) for @held;
            @held = ();
        }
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
