"""Inspect per-operation page reuse and native ring lifetime outside timed runs."""
import json
import re
import sys

from resident_phases import TC, TMP, OUT, ROOT, checkout, build_one, host, EXT

def main():
    spec=host.read(ROOT/"benches/resident_sources.json")["candidate_witness"]
    src=checkout(spec,"native-witness",spec["revision"])
    frozen=TMP/"caller"/"benches"/"transfer.rs"
    exe=build_one(src,TMP/"target-witness",frozen)
    m=host.read(OUT/"meta.json")
    m["executables"]["witness"]=exe
    host.save(OUT/"witness-build.json",m)
    _,trace=host.run_one(OUT,EXT,m,"witness","native-ring-witness",3,spec["env"],True)
    counts={p:len(re.findall(p,trace,flags=re.M)) for p in spec["counts"]}
    host.save(OUT/"witness-counts.json",counts)
    assert counts==spec["counts"],counts
if __name__=="__main__":main()
