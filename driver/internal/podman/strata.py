import os,re,sys,tempfile
with open('/run/secrets/ai-box-api-key') as source: raw=source.read(258)
if len(raw)>257: raise SystemExit('Invalid serving credential')
key=raw.strip()
if not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', key): raise SystemExit('Invalid serving credential')
if len(sys.argv)!=2: raise SystemExit('Invalid runtime configuration')
with tempfile.NamedTemporaryFile(mode='w',prefix='strix-strata-',suffix='.json',dir='/tmp',delete=False) as config:
 config.write(sys.argv[1])
os.environ['STRATA_API_KEY']=key
command=['/opt/strata/terminal/serve/server.py','--engine','strata','--config',config.name,'--offline','--strict-model','--host','0.0.0.0','--port','8080']
os.execv(sys.executable,[sys.executable,*command])