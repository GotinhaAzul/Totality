"""Actual two-loopback, image attachment and Settings regression. No real credentials."""
import argparse, contextlib, http.server, json, struct, tempfile, threading, tomllib, zlib
from pathlib import Path
from settings_endpoint_keys import Gateway, KEY_A, SettingsPane, edit, flush, popup, url, back

def png():
    def chunk(tag,data):
        return struct.pack('>I',len(data))+tag+data+struct.pack('>I',zlib.crc32(tag+data)&0xffffffff)
    return b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',2,2,8,2,0,0,0))+chunk(b'IDAT',zlib.compress(b'\0'+b'\xff\0\0'*2+b'\0'+b'\0\0\xff'*2))+chunk(b'IEND',b'')

class VisionGateway(Gateway):
    def do_POST(self):
        self.note()
        body=self.rfile.read(int(self.headers.get('Content-Length','0')))
        if self.path.endswith('/chat/completions'):
            obj=json.loads(body)
            image_count=sum(1 for item in obj.get('messages',[]) for part in (item.get('content') if isinstance(item.get('content'),list) else []) if part.get('type')=='image_url')
            self.server.media.append({'image_count':image_count,'old_bearer':self.headers.get('Authorization')=='Bearer '+KEY_A})
            data='data: '+json.dumps({'choices':[{'index':0,'delta':{'content':'Loopback diagnostic description.'},'finish_reason':None}]})+'\n\ndata: '+json.dumps({'choices':[{'index':0,'delta':{},'finish_reason':'stop'}]})+'\n\ndata: [DONE]\n\n'
            self.reply(data.encode(),'text/event-stream')
        else:self.reply({},status=404)

def server(st):
    s=st.enter_context(http.server.ThreadingHTTPServer(('127.0.0.1',0),VisionGateway));s.events=[];s.media=[]
    threading.Thread(target=s.serve_forever,daemon=True).start();st.callback(s.shutdown);return s

def lane(bin,mode,kind,red):
    with contextlib.ExitStack() as st:
        a,b=server(st),server(st)
        root=Path(st.enter_context(tempfile.TemporaryDirectory(prefix='tot-vision-binding-')))
        (root/'workspace').mkdir(); (root/'config').mkdir(); (root/'workspace/fixture.png').write_bytes(png())
        c=root/'config/config.toml'
        raw='[model]\nendpoint='+json.dumps(url(a))+'\nmodel="local-fixture"\n[vision]\nmodel="vision-fixture"\napi_key='+json.dumps(KEY_A)+'\n'
        if kind=='explicit':raw+='endpoint='+json.dumps(url(a))+'\n'
        c.write_text(raw)
        p=SettingsPane(root,bin,a.server_port,mode,reuse=True);st.callback(p.cleanup);p.ready()
        key='model.endpoint' if kind=='inherited' else 'vision.endpoint'
        def value():
            sec,k=key.split('.');return tomllib.loads(c.read_text()).get(sec,{}).get(k)
        popup(p,key);edit(p,url(b))
        p.wait(lambda: value()==url(b) or p.shown('Clear vision.api_key') or p.shown('clear vision.api_key'),'blocked or saved changed vision endpoint')
        saved=value()==url(b);flush(p)
        if red:
            assert saved
            p.wait(lambda:not p.shown('Settings · '+key),'editor saved'); p.close_settings()
            p.paste('Explain @fixture.png');p.tx(b'\r')
            p.wait(lambda: any(e['image_count']>0 and e['old_bearer'] for e in b.media),'vision image request at new gateway with old marker')
        else:
            assert not saved and c.read_text()==raw and not b.events
            back(p,key);p.close_settings()
            # Prove dedicated vision key and user image still work on original destination.
            p.paste('Explain @fixture.png');p.tx(b'\r')
            p.wait(lambda:any(e['image_count']>0 and e['old_bearer'] for e in a.media),'vision image at original gateway')
            assert not b.events
        print(json.dumps({'frontend':mode,'vision_destination':kind,'red':red,'changed_saved':saved,'old_gateway_image_requests':a.media,'new_gateway_image_requests':b.media,'new_gateway_requests':len(b.events)}),flush=True)
if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary');parser.add_argument('--expect-red',action='store_true')
    args=parser.parse_args();binary=str(Path(args.binary).resolve());red=args.expect_red
    for mode in ('classic','tern'):
        for kind in ('inherited','explicit'):lane(binary,mode,kind,red)
