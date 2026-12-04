import contextlib,subprocess,socket,time,os
from pathlib import Path
HERE=Path(__file__).resolve().parent
@contextlib.contextmanager
def three_hosts(base,work):
    sockets=[];ports=[]
    for _ in range(3):
        s=socket.socket();s.bind(('127.0.0.1',0));ports.append(s.getsockname()[1]);sockets.append(s)
    template=(HERE/'Caddyfile.template').read_text()
    config='{\n admin off\n auto_https off\n}\n'
    for port in ports:
        config+=template.replace('$served_hostname','http://127.0.0.1:'+str(port)).replace('127.0.0.1:7700',base.removeprefix('http://')).replace(':7700:',':'+base.rsplit(':',1)[1]+':')+'\n'
    cfg=work/'Caddyfile';cfg.write_text(config)
    for s in sockets:s.close()
    log=open(work/'caddy.log','wb')
    process=subprocess.Popen([str(HERE/'caddy/caddy'),'run','--config',str(cfg),'--adapter','caddyfile'],env={**os.environ,'XDG_CONFIG_HOME':str(work),'XDG_DATA_HOME':str(work)},stdout=log,stderr=subprocess.STDOUT)
    try:
        deadline=time.monotonic()+10
        for port in ports:
            while True:
                if process.poll() is not None:raise RuntimeError('Caddy exited: '+(work/'caddy.log').read_text()[-2000:])
                try:
                    with socket.create_connection(('127.0.0.1',port),.1):break
                except OSError:
                    if time.monotonic()>deadline:raise
                    time.sleep(.02)
        yield ['http://127.0.0.1:'+str(p) for p in ports]
    finally:
        process.terminate()
        try:process.wait(5)
        except subprocess.TimeoutExpired:process.kill();process.wait()
        log.close()
