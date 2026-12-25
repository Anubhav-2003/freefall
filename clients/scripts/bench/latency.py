"""Typed request to first command batch, over the socket. argv: port, command..."""
import asyncio,json,statistics as st,struct,subprocess,sys,time,io,os,random
from websockets.asyncio.client import connect
from PIL import Image
port=int(sys.argv[1]); cmd=sys.argv[2:]
b=io.BytesIO(); random.seed(1)
Image.frombytes("RGB",(160,100),random.randbytes(48000)).resize((1280,800)).save(b,"JPEG",quality=80); jpg=b.getvalue()
def cpu(pid):
    m,s=subprocess.check_output(["ps","-o","time=","-p",str(pid)]).decode().strip().rsplit(":",1); return int(m.split(":")[-1])*60+float(s)
async def main():
    p=subprocess.Popen(cmd,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    try:
        for _ in range(8000):
            try: ws=await connect(f"ws://127.0.0.1:{port}/v1/session",proxy=None,max_size=None); break
            except OSError: await asyncio.sleep(.005)
        send=lambda t,d: ws.send(json.dumps(dict(type=t,data=d)))
        await send("session.create",dict(modes=["dry-run"],mode="dry-run",platform="macos",displays=[dict(id=1,width_pt=1280.,height_pt=800.,scale=1.,origin=[0.,0.])]))
        seq=0
        async def frame():
            nonlocal seq; seq+=1; await ws.send(struct.pack(FMT,1,float(seq),seq)+jpg)
        await frame(); await asyncio.sleep(.3); out={}
        for text in ("zoom in","scroll down","press escape"):
            first=[];done=[]
            for i in range(20):
                await frame(); await asyncio.sleep(.01)
                t=time.perf_counter(); await send("input.text.append",dict(text=text)); f=None
                while True:
                    e=json.loads(await asyncio.wait_for(ws.recv(),10))
                    if e["type"]=="error": sys.exit(str(e))
                    if e["type"]=="computer.commands" and f is None: f=time.perf_counter()-t
                    if e["type"]=="computer.commands":
                        await send("computer.command.results",dict(results=[dict(cmd_id=c["cmd_id"],ok=True,at=1.0) for c in e["data"]["cmds"]]))
                    if e["type"]=="computer.label.updated" and e["data"]["label"]=="Listening" and f: break
                first.append((f or 9)*1e3); done.append((time.perf_counter()-t)*1e3)
            print(f"  {text!r}: first command median {st.median(first):.2f} ms (worst {max(first):.2f}), done {st.median(done):.1f} ms")
        c=cpu(p.pid); t=time.perf_counter()
        for i in range(300): await frame()
        await ws.ping(); await asyncio.sleep(1)
        rss=int(subprocess.check_output(["ps","-o","rss=","-p",str(p.pid)]))/1024
        print(f"  300 frames of {len(jpg)//1024} KB: {cpu(p.pid)-c:.2f} s CPU, resident {rss:.1f} MB")
        await ws.close()
    finally: p.terminate(); p.wait(5)
FMT=">BdI"
asyncio.run(main())
