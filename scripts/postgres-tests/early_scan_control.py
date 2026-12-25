#!/usr/bin/env python3
"""A LIMIT over a table whose last rows are slow.

Where the server knows the LIMIT, it does not read them. A COPY that is stopped here is read to its
end before the transaction ends, in both engines.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import time
from cluster import Cluster,DATABASE
from codec_control import literal

def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ['cli','oracle','extension','out']:parser.add_argument('--'+name,type=Path,required=True)
    args=parser.parse_args();out=args.out.resolve();out.mkdir(parents=True,exist_ok=False);results=[]
    with Cluster(out/'cluster') as cluster:
        for name,condition,limit in [('limit-at-server','i>0',2),('limit-here','hash(i) IS NOT NULL',None)]:
            elapsed={}
            for engine in ['cpp','rust']:
                cluster.reset()
                cluster.sql("CREATE VIEW slow_tail AS SELECT i FROM generate_series(1,8192) i CROSS JOIN LATERAL pg_sleep(CASE WHEN i>4096 THEN 0.0003 ELSE 0 END);",database=DATABASE)
                secrets=out/(name+'-'+engine+'-secrets');secrets.mkdir()
                load='LOAD '+literal(str(args.extension.resolve()))+';' if engine=='cpp' else 'LOAD postgres;'
                sql='SET secret_directory='+literal(str(secrets))+';'+load+f" ATTACH 'dbname=postgresscanner' AS p(TYPE postgres); SELECT * FROM p.slow_tail WHERE {condition} LIMIT 1;"
                binary=args.oracle if engine=='cpp' else args.cli
                start=time.monotonic()
                run=subprocess.run([str(binary.resolve()),'-batch','-bail','-csv','-noheader','-init','/dev/null',':memory:'],input=sql,env=cluster.environment,text=True,capture_output=True,timeout=60)
                elapsed[engine]=time.monotonic()-start
                stem=name+'.'+engine
                (out/(stem+'.sql')).write_text(sql);(out/(stem+'.stdout')).write_text(run.stdout);(out/(stem+'.stderr')).write_text(run.stderr)
                in_time=elapsed[engine]<(limit or elapsed['cpp']*1.2+1)
                results.append(dict(name=name,engine=engine,exit=run.returncode,elapsed_seconds=elapsed[engine],passed=run.returncode==0 and run.stdout.strip()=='1' and in_time))
                print(json.dumps(results[-1]),flush=True)
    (out/'verification.json').write_text(json.dumps(dict(cases=results,server_stopped=json.loads((out/'cluster/cluster.json').read_text())['server_stopped'],sha256={name:hashlib.sha256(getattr(args,name).read_bytes()).hexdigest() for name in ['cli','oracle','extension']}),indent=2)+'\n')
    if not all(r['passed'] for r in results):raise SystemExit(1)
if __name__=='__main__':main()
