#!/usr/bin/env python3
"""Exercise a bound work-seat launch on an actual PTY with a synthetic Diocles authority."""
import argparse
import json
import os
import pty
import select
import signal
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BRIDGE = (ROOT / 'crates/vapor-providers/src/managed_codex.mjs').read_text()
KEY = '1' * 64
FOREIGN = '2' * 64

FIXTURE = '''
import {existsSync,readFileSync,writeFileSync,unlinkSync} from 'node:fs';
import {join} from 'node:path';
const base=process.argv[2];
const row=id=>({id,email:id+'@example.test'});
const flag=name=>existsSync(join(base,name));
export const codexProfileHomes=(_c,id)=>({work:{home:join(base,'codex-profiles',(id==='one'?'1':'2').repeat(64),'home')}});
export const accountAllowedHere=(c,_f,id)=>id==='one'||c.bothHere===true;
export const localCodexCapacity=async c=>({accounts:c.localCodex.profiles.map(p=>({id:p.id,usable:true})),holdBack:c.reserveLastAccount===true&&flag('anotherSpent')});
export const inspectCodexProfileQualification=async({id})=>({qualified:!flag('expired'),custody:flag('fenced')?'needs_reconciliation':'available',accountKey:'3'.repeat(64)});
export const qualifyCodexProfile=async()=>{if(flag('expired'))unlinkSync(join(base,'expired'));return{state:'collected'}};
export const resolveCodexProfile=async()=>({profileKey:'1'.repeat(64),accountKey:'3'.repeat(64),executable:join(base,'client'),lockDir:base,home:base,sqliteHome:join(base,'sqlite')});
export const directCodexEnvironment=(p,env)=>({...env,CODEX_HOME:p.home,CODEX_SQLITE_HOME:p.sqliteHome});
export const verifyCodexProfileAuth=async()=>{
 if(flag('removeSeatAtAuth')){const path=join(base,'.config/diocles/config.json');const cfg=JSON.parse(readFileSync(path));cfg.localCodex.profiles=cfg.localCodex.profiles.filter(s=>s.id!=='one');writeFileSync(path,JSON.stringify(cfg));}
 if(flag('enableReserveAtAuth')){const path=join(base,'.config/diocles/config.json');const cfg=JSON.parse(readFileSync(path));cfg.reserveLastAccount=true;writeFileSync(path,JSON.stringify(cfg));}
 return {identityVerified:true,accountKey:'3'.repeat(64),status:{}};
};
export const withQualifiedClient=async(_args,fn)=>{
 const first={kind:'primary',usedPercent:12,windowDurationMins:300,resetsAt:2100000000};
 const second={kind:'secondary',usedPercent:34,windowDurationMins:10080,resetsAt:2100000000};
 const windows=flag('weeklyOnly')?[{...second,kind:'primary'}]:[first,second];
 const account={type:'chatgpt',email:'one@example.test',planType:'plus',accountId:flag('identityConflict')?'other':'mock'};
 const client={request:async n=>n==='account/read'?{account}:{accountId:'mock'}};
 return {state:'collected',result:await fn(client,{emailMatchesExpected:true},{windows})};
};
export const summarizeCodexWindows=()=>({quotaLimited:flag('limited')});
export const modelHold=()=>null;
export const readJSON=async()=>null;
export const applyCodexQuota=()=>true;
export const writePrivate=async()=>{};
export const managedSessions=async()=>({live:[],open:flag('fenced')?[null]:[]});
export const managedProfileLock=async(_p,fn)=>await fn();
export const openManagedSession=async(_p,r)=>{writeFileSync(join(base,'record'),JSON.stringify(r));return r;};
export const markManagedSession=async(_p,r,patch)=>{const n={...r,...patch};writeFileSync(join(base,'record'),JSON.stringify(n));return n};
export const closeManagedSession=async()=>{unlinkSync(join(base,'record'));};
'''


def setup(home):
    source = home / 'owner/runner/src'
    source.mkdir(parents=True)
    (source/'fixture.mjs').write_text(FIXTURE)
    for name in ['codex-profiles','account-policy','local-codex-capacity','managed-sessions','files']:
        (source / f'{name}.mjs').write_text("export * from './fixture.mjs';\n")
    owner = source.parent / 'bin/diocles'; owner.parent.mkdir(); owner.write_text('fixture'); owner.chmod(0o700)
    alias = home / '.local/bin/diocles'; alias.parent.mkdir(parents=True); alias.symlink_to(owner)
    config = home / '.config/diocles/config.json'; config.parent.mkdir(parents=True)
    config.write_text(json.dumps({'device':{'id':'local'}, 'localCodex':{'enabled':True,'authorityDeviceId':'local','profiles':[{'id':i,'email':f'{i}@example.test'} for i in ['one','two']]}}))
    client=home/'client';client.write_text('''#!/usr/bin/env python3
import json,os,sys
from pathlib import Path
h=Path(os.environ['CODEX_HOME']);r=json.loads((h/'record').read_text());assert os.tcgetpgrp(0)==os.getpgrp()==os.getpid()==r['pid']==r['pgid'];assert os.environ['CODEX_SQLITE_HOME']==str(h/'sqlite');assert 'forced_login_method="chatgpt"' in sys.argv;print('BOUND-PTY-OK');
''');client.chmod(0o700)


def main(binary):
    with tempfile.TemporaryDirectory() as temp:
        home=Path(temp);setup(home)
        node=shutil.which('node'); assert node, 'Node is required for the synthetic Diocles authority'
        def command(mode,*args):return [node,'--input-type=module','-e',BRIDGE,'--',mode,str(home),*map(str,args)]
        def read(mode,*args):return json.loads(subprocess.check_output(command(mode,*args),timeout=5))
        roster=read('inventory');assert [(s['ready'],s['reason']) for s in roster]==[(True,'ready'),(False,'other_machine')]
        (home/'expired').touch(); assert read('qualify',FOREIGN)['reason']=='other_machine' and (home/'expired').exists(); assert read('qualify',KEY)['ready']
        obs=read('observe',KEY); assert obs['subject']=='mock' and obs['usage']['five_hour']['used']==1200 and obs['usage']['weekly']['window_secs']==604800
        (home/'weeklyOnly').touch(); weekly=read('observe',KEY)['usage']; assert weekly['five_hour'] is None and weekly['weekly']['used']==3400; (home/'weeklyOnly').unlink()
        (home/'identityConflict').touch(); conflict=subprocess.run(command('observe',KEY),capture_output=True,timeout=5); assert conflict.returncode and not conflict.stdout; (home/'identityConflict').unlink()
        bad=subprocess.run(command('launch',KEY,binary,'--config','model_provider="other"'),capture_output=True,timeout=5);assert bad.returncode and not (home/'record').exists()
        (home/'limited').touch(); denied=subprocess.run(command('launch',KEY,binary),capture_output=True,timeout=5);assert denied.returncode and not (home/'record').exists();(home/'limited').unlink()
        config_path=home/'.config/diocles/config.json'
        initial=config_path.read_text()
        (home/'removeSeatAtAuth').touch(); withdrawn=subprocess.run(command('launch',KEY,binary),capture_output=True,timeout=5)
        assert withdrawn.returncode and not (home/'record').exists(); (home/'removeSeatAtAuth').unlink(); config_path.write_text(initial)
        config=json.loads(initial); config['bothHere']=True; config_path.write_text(json.dumps(config))
        (home/'enableReserveAtAuth').touch(); (home/'anotherSpent').touch()
        refused=subprocess.run(command('launch',KEY,binary),capture_output=True,timeout=5)
        assert refused.returncode and b'reserve_held' in refused.stderr and not (home/'record').exists()
        assert all(s['reason']=='reserve_held' for s in read('inventory')) and read('observe',KEY)['reason']=='reserve_held'
        (home/'anotherSpent').unlink(); (home/'enableReserveAtAuth').unlink()
        assert all(s['ready'] for s in read('inventory'))  # Both seats have room with reserve enabled.
        pid,master=pty.fork()
        if pid==0: os.execv(node,command('launch',KEY,binary,'--model','fixture'))
        output=b'';end=time.monotonic()+15
        try:
            while time.monotonic()<end:
                if not select.select([master],[],[],max(0,end-time.monotonic()))[0]:break
                try:data=os.read(master,8192)
                except OSError:break
                if not data:break
                output+=data
            assert b'BOUND-PTY-OK' in output, output[-900:]
        finally:
            os.close(master)
            deadline=time.monotonic()+4
            while time.monotonic()<deadline:
                found,status=os.waitpid(pid,os.WNOHANG)
                if found:break
                time.sleep(.05)
            else:
                os.kill(pid,signal.SIGKILL)
                _,status=os.waitpid(pid,0)
        assert os.waitstatus_to_exitcode(status)==0 and not (home/'record').exists()
        print('Managed work seat identity, assignment, denied override, quota, PTY foreground group and custody cleanup passed.')

if __name__=='__main__':
    parser=argparse.ArgumentParser(); parser.add_argument('--vapor',type=Path,default=ROOT/'target/debug/vapor'); main(parser.parse_args().vapor.resolve())
