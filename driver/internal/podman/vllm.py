import os,re,sys
with open('/run/secrets/ai-box-api-key') as source: raw=source.read(258)
if len(raw)>257: raise SystemExit('Invalid serving credential')
key=raw.strip()
if not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', key): raise SystemExit('Invalid serving credential')
adapter,*args=sys.argv[1:]
if adapter == 'vllm_rocm_v1':
 os.environ['VLLM_API_KEY']=key
 command=['-m','vllm.entrypoints.openai.api_server',*args]
elif adapter == 'strata_hip_v1' and not args:
 os.environ['STRATA_API_KEY']=key
 command=['/opt/strata/terminal/serve/server.py','--engine','strata','--config','/run/ai-box-strata.json','--offline','--strict-model','--host','0.0.0.0','--port','8080']
else: raise SystemExit('Unknown adapter')
os.execv(sys.executable,[sys.executable,*command])