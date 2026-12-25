"""Start a brain, time until it accepts a session, read its memory. argv: port, command..."""
import json,subprocess,sys,time,asyncio,os
from websockets.asyncio.client import connect
port=int(sys.argv[1]); cmd=sys.argv[2:]
async def main():
    t=time.perf_counter(); p=subprocess.Popen(cmd,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    try:
        while True:
            try: ws=await connect(f"ws://127.0.0.1:{port}/v1/session",proxy=None); break
            except OSError:
                if p.poll() is not None or time.perf_counter()-t>30: sys.exit(f"brain did not start ({p.poll()})")
                await asyncio.sleep(.002)
        up=time.perf_counter()-t
        await ws.send(json.dumps(dict(type="session.create",id="e1",data=dict(client="bench/1",protocol=1,mode="dry-run",displays=[dict(id=1,x=0,y=0,width=1280,height=800,scale=1)]))))
        r=json.loads(await asyncio.wait_for(ws.recv(),10))
        first=time.perf_counter()-t
        await asyncio.sleep(1)
        rss=int(subprocess.check_output(["ps","-o","rss=","-p",str(p.pid)]))/1024
        print(f"accepts {up*1000:.0f} ms, first reply {first*1000:.0f} ms ({r['type']}), resident {rss:.1f} MB")
        await ws.close()
    finally:
        p.terminate(); p.wait(5)
asyncio.run(main())
