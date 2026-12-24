# each altered input has to turn the check red, and as it is it has to pass
O=/tmp/old.log; B=/tmp/both.log; ok=0
try(){ what=$1; f=$2; shift 2; cp $O /tmp/a.old; cp $B /tmp/a.both; perl -i -pe "$1" /tmp/a.$f; { cmp -s $O /tmp/a.old && cmp -s $B /tmp/a.both; } && { echo "ALTERED $what: nothing changed"; ok=1; return; }
  python3 /tmp/pairs.py /tmp/a.old /tmp/a.both > /tmp/a.out; r=$?; echo "ALTERED $what | rc=$r | $(tail -1 /tmp/a.out) | $(grep -m1 'NOT EXPLAINED' /tmp/a.out | cut -c1-260)"; [ $r = 1 ] && grep -q '^NOT EXPLAINED' /tmp/a.out || ok=1; }
try "another kind of change on the later day" both 's/^(ROW new \| published \| same variant \| 7 .*2026-10-02 )downgraded/$1upgraded/'
try "the last release stored nothing for both" old 's/^STORED oh_kinds_0_0.*\n//'
try "one more line for the child with the second finding" both 's/^(ROW new \| published \| own variant \| 3 \|.*)$/$1; own 2026-10-02 x/'
try "the late change is told twice" both 's/^(ROW new \| published \| same variant \| 6 \|.*)$/$1; own ALERT 2026-10-02 open withheld false/'
try "the last release did tell the second child" old 's/^(ANSWER oh_kinds_0)_0( \| 900006 .*)$/$1_0$2\n$1_1$2/'
try "another class now for one child" both 's/^(NOW published \| same variant \| 6 .*?"class":")plp/$1vus/'
try "a dataset that was not compared again" both 's/^(AGAIN published \| same variant .*waits )0/${1}3/'
try "a release with news tells nothing" both 's/^(CONTROL published \| none .*classes \| )\d+/${1}0/'
exit $ok
