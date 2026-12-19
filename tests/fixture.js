const { Server, utils } = require('ssh2');
const { generateKeyPairSync } = require('node:crypto');
const { once } = require('node:events');
const net = require('node:net');

async function createFixture({ ed25519 = false, directTcpip = false, forwardOut = false } = {}) {
  const rsa = () => generateKeyPairSync('rsa', { modulusLength:2048, privateKeyEncoding:{ type:'pkcs1',format:'pem' }, publicKeyEncoding:{ type:'spki',format:'pem' } }).privateKey;
  const key = ed25519 ? utils.generateKeyPairSync('ed25519').private : rsa();
  const keyAuth = ed25519 ? utils.generateKeyPairSync('ed25519').private : rsa();
  const publicKey = utils.parseKey(keyAuth).getPublicSSH();
  const clients = new Set(), files = new Map([['/home/test/hello.txt',Buffer.from('Hello from SFTP · 你好，世界！\n')]]);
  const dirs = new Set(['/home/test']);
  const windows = [], commands = [], authentications=[];
  const forwarded = [];
  // ssh2 advertises group-exchange but does not implement it for its server.
  const server = new Server({ hostKeys:[key], algorithms: { kex: { remove: ['diffie-hellman-group-exchange-sha256'] } }, debug: process.env.MOCHI_SSH_DEBUG ? message => console.error(message) : undefined }, client => {
    clients.add(client);client.on('error',error=>{if(process.env.MOCHI_SSH_DEBUG)console.error(error.message);});client.on('close',()=>clients.delete(client));
    client.on('authentication',ctx=>{
      authentications.push(ctx.method);
      if(ctx.username!=='test')return ctx.reject();
      if(ctx.method==='password'&&ctx.password==='test-secret')return ctx.accept();
      if(ctx.method==='publickey'&&ctx.key.data.equals(publicKey)) {
        if(!ctx.signature || utils.parseKey(keyAuth).verify(ctx.blob,ctx.signature,ctx.hashAlgo)) return ctx.accept();
      }
      if(ctx.method==='keyboard-interactive')return ctx.prompt([{prompt:'Verification code: ',echo:false}],answers=>answers[0]==='123456'?ctx.accept():ctx.reject());
      ctx.reject(['password','publickey','keyboard-interactive']);
    });
    client.on('ready',()=>{
      client.on('session',accept=>{
        const session=accept();
        session.on('pty',(accept,_reject,info)=>{windows.push(info);accept();});
        session.on('window-change',(accept,_reject,info)=>{windows.push(info);if(accept)accept();});
        session.on('exec',(accept,_reject,info)=>{
          const stream=accept(); commands.push(info.command);
          if(info.command==='__agent_wait')return;
          if(info.command==='__agent_stream'){
            const bytes=Buffer.from('你好，实时输出\n');stream.write(bytes.subarray(0,1));
            setTimeout(()=>{if(!stream.destroyed){stream.write(bytes.subarray(1));stream.stderr.write('实时错误\n');}},40);
            return;
          }
          if(info.command==='__agent_stderr'){stream.write('partial output\n');stream.stderr.write('test failure\n');stream.exit(7);stream.end();return;}
          if(info.command==='__agent_large'){stream.write(Buffer.alloc(120000,65));stream.exit(0);stream.end();return;}
          stream.write((info.command.startsWith('echo ')?info.command.slice(5):'ok: '+info.command)+'\n');stream.exit(0);stream.end();
        });
        session.on('shell',accept=>{
          const stream=accept();let pending='',cwd='/home/test';
          stream.write('\x1b[32mWelcome to Mochi_SSH test server\x1b[0m\r\n你好，世界！\r\ntest@mochi_ssh:~$ ');
          stream.on('data',data=>{
            pending+=data.toString();
            if(/[\r\n]/.test(pending)) {
              const command=pending.trim();pending='';commands.push(command);
              if(command==='exit'){stream.exit(0);stream.end();return;}
              let output;
              if(command.startsWith('cd ')){cwd=command.slice(3).trim();output='';}
              else if(command==='pwd')output=cwd;
              else output=command.startsWith('echo ')?command.slice(5):'ok: '+command;
              stream.write(command+'\r\n'+output+'\r\ntest@mochi_ssh:~$ ');
            }
          });
        });
        session.on('sftp',accept=>{
          const channel=accept(), handles=new Map();let next=0;
          const attrs=(directory,size=0)=>({mode:(directory?0o040755:0o100644),uid:1000,gid:1000,size,atime:1700000000,mtime:1700000000});
          const status=(id,code)=>channel.status(id,code);
          channel.on('REALPATH',(id,p)=>channel.name(id,[{filename:p==='.'?'/home/test':p,longname:p,attrs:attrs(true)}]));
          channel.on('OPENDIR',(id,p)=>{const h=Buffer.from(String(++next));handles.set(h.toString(),{type:'dir',path:p,read:false});channel.handle(id,h);});
          channel.on('READDIR',(id,h)=>{
            const item=handles.get(h.toString());if(!item)return status(id,9);
            if(item.read)return status(id,1);item.read=true;
            const entries=item.path==='/home/test'?[...files].map(([p,b])=>({filename:p.split('/').pop(),longname:p,attrs:attrs(false,b.length)})):[{filename:'test',longname:'test',attrs:attrs(true)}];
            channel.name(id,entries);
          });
          const stat=(id,p)=>{const b=files.get(p);if(b)channel.attrs(id,attrs(false,b.length));else if(['/','/home','/home/test'].includes(p)||dirs.has(p))channel.attrs(id,attrs(true));else status(id,2);};
          channel.on('STAT',stat);channel.on('LSTAT',stat);
          channel.on('OPEN',(id,p,flags)=>{if(process.env.MOCHI_SSH_DEBUG)console.log('OPEN',p,flags);if(!files.has(p)){if((flags&8)||String(flags).includes('w'))files.set(p,Buffer.alloc(0));else return status(id,2);}if((flags&16)||String(flags).includes('w'))files.set(p,Buffer.alloc(0));const h=Buffer.from(String(++next));handles.set(h.toString(),{type:'file',path:p});channel.handle(id,h);});
          channel.on('FSTAT',(id,h)=>{const item=handles.get(h.toString());if(item)stat(id,item.path);else status(id,9);});
          channel.on('READ',(id,h,offset,length)=>{const item=handles.get(h.toString()),b=item&&files.get(item.path);if(!b)return status(id,9);if(offset>=b.length)return status(id,1);channel.data(id,b.subarray(offset,offset+length));});
          channel.on('WRITE',(id,h,offset,data)=>{const item=handles.get(h.toString());if(!item)return status(id,9);const b=files.get(item.path),out=Buffer.alloc(Math.max(b.length,offset+data.length));b.copy(out);data.copy(out,offset);files.set(item.path,out);status(id,0);});
          channel.on('FSETSTAT',(id)=>status(id,0));channel.on('SETSTAT',(id)=>status(id,0));
          channel.on('CLOSE',(id,h)=>{handles.delete(h.toString());status(id,0);});
          channel.on('MKDIR',(id,p)=>{dirs.add(p);status(id,0);});
          channel.on('RENAME',(id,oldPath,newPath)=>{if(!files.has(oldPath))return status(id,2);files.set(newPath,files.get(oldPath));files.delete(oldPath);status(id,0);});
        });
      });
      client.on('tcpip',(accept,reject,info)=>{
        if(directTcpip) {
          const upstream=net.connect(info.destPort,info.destIP,()=>{
            const stream=accept();
            stream.pipe(upstream);upstream.pipe(stream);
            stream.on('close',()=>upstream.destroy());
            upstream.on('close',()=>stream.end());
            upstream.on('error',()=>stream.destroy());
          });
          upstream.on('error',()=>reject&&reject());
          return;
        }
        const stream=accept();stream.on('data',data=>stream.write(Buffer.from('tunnel: '+data)));
      });
      client.on('request',(accept,reject,name,info)=>{
        if(name==='tcpip-forward') {
          forwarded.push(info);
          accept&&accept();
          if(forwardOut) setTimeout(()=>{
            client.forwardOut(info.bindAddress&&info.bindAddress!=='0.0.0.0'?info.bindAddress:'127.0.0.1',info.bindPort,'127.0.0.1',50000,(error,stream)=>{
              if(error)return;
              stream.on('data',data=>stream.write(Buffer.from('remote: '+data)));
            });
          },80);
        } else if(name==='cancel-tcpip-forward') {
          accept&&accept();
        } else if(accept) accept();
      });
    });
  });
  server.listen(0,'127.0.0.1');await once(server,'listening');
  return { port:server.address().port, key,keyAuth,files,dirs,forwarded,windows,commands,authentications, close:async()=>{for(const client of clients){if(typeof client.end==='function')client.end();else if(typeof client.destroy==='function')client.destroy();}await new Promise(resolve=>server.close(resolve));} };
}
module.exports={createFixture};
