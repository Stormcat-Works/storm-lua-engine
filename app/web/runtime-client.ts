import type {Command} from '../shared/session.js';

export interface RuntimeWorkerLike extends EventTarget {
 postMessage(message: unknown): void;
 terminate(): void;
}

export class RuntimeClient {
 #counter=1;#disposed=false;readonly #pending=new Map<number,{resolve(v:unknown):void;reject(e:Error):void}>();
 constructor(readonly worker:RuntimeWorkerLike,private readonly onDispose?:()=>void){
  worker.addEventListener('message',e=>{
   const r=(e as MessageEvent).data as {id?:number;ok?:boolean;value?:unknown;error?:string}|undefined;
   if(!r||r.id===undefined)return;
   const p=this.#pending.get(r.id);if(!p)return;
   this.#pending.delete(r.id);
   if(r.ok)p.resolve(r.value);else p.reject(new Error(r.error??'Worker失敗'));
  });
  worker.addEventListener('error',e=>this.dispose(new Error((e as ErrorEvent).message||'Worker失敗')));
  worker.addEventListener('messageerror',()=>this.dispose(new Error('Workerの値を読み取れません')));
 }
 get disposed():boolean{return this.#disposed;}
 request(command:Command):Promise<unknown>{
  if(this.#disposed)return Promise.reject(new Error('Runtime Workerは終了しています'));
  const id=this.#counter++;
  return new Promise((resolve,reject)=>{
   this.#pending.set(id,{resolve,reject});
   try{this.worker.postMessage({kind:'command',id,command});}
   catch(error){this.#pending.delete(id);reject(error);}
  });
 }
 dispose(error=new Error('実行を中断しました')):void {
  if(this.#disposed)return;
  this.#disposed=true;
  this.onDispose?.();
  for(const p of this.#pending.values())p.reject(error);
  this.#pending.clear();
  this.worker.terminate();
 }
}
