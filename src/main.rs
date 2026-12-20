use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, env, fs, io::{self, Read}, path::PathBuf, process};

#[derive(Parser)]
#[command(name="recall", version, about="Local-first structured memory for agents")]
struct Cli {
    /// Database file (defaults to ./recall.db, or RECALL_DB)
    #[arg(long, global=true, env="RECALL_DB")]
    db: Option<PathBuf>,
    #[command(subcommand)] command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Store a memory. BODY is plain text or a JSON value; --file reads the body from a file.
    Add {
        #[arg(long)] kind: String,
        #[arg(long)] title: String,
        #[arg(long)] body: Option<String>,
        #[arg(long)] file: Option<PathBuf>,
        #[arg(long, value_delimiter=',')] tags: Vec<String>,
        /// When the recorded event actually happened (ISO 8601 recommended), if different from now
        #[arg(long)] date: Option<String>,
        /// Optional idempotency key; adding a record whose key exists returns the existing id
        #[arg(long)] key: Option<String>,
    },
    /// Show one memory by id
    Get { id: i64 },
    /// Change a memory's kind, title, body, tags, or date (only supplied fields change)
    Update {
        id: i64,
        #[arg(long)] kind: Option<String>,
        #[arg(long)] title: Option<String>,
        #[arg(long)] body: Option<String>,
        #[arg(long, value_delimiter=',')] tags: Option<Vec<String>>,
        /// When the recorded event actually happened (ISO 8601 recommended)
        #[arg(long)] date: Option<String>,
    },
    /// Permanently remove a memory and its links
    Delete { id: i64 },
    /// Show the append-only update/delete history for a memory (works for deleted ids too)
    History { id: i64 },
    /// Full-text search across titles, kinds, bodies, and tags; queries that are not valid FTS5 are retried as a literal phrase
    Search { query: String, #[arg(long, default_value_t=20)] limit: usize },
    /// Create a directed, labeled relation from one memory to another
    Link { from: i64, to: i64, #[arg(long, default_value="related")] label: String },
    /// List links for a memory
    Related { id: i64 },
    /// Export all memories and links as JSON or readable Markdown
    Export { #[arg(long, default_value="json")] format: String, #[arg(long)] output: Option<PathBuf> },
    /// Filter/query records using a small SQL-like expression: kind=note, key=abc, tag=rust, title~phrase, body~phrase, or an event_at range like event_at>=2026-01-01
    Query {
        expression: String,
        #[arg(long, default_value_t=100)] limit: usize,
        /// Skip the first N matching records
        #[arg(long, default_value_t=0)] offset: usize,
        /// Sort by field[:asc|:desc]; fields: id, created_at, updated_at, title, kind, event_at
        #[arg(long)] sort: Option<String>,
        /// Print only the number of matching records
        #[arg(long)] count_only: bool,
    },
    /// Import memories from JSONL ({kind,title,body,tags,date,key} per line) from stdin or --file; duplicate keys are skipped
    Import { #[arg(long)] file: Option<PathBuf> },
    /// Rebuild the full-text index from the memories table (corruption recovery)
    Reindex,
}
#[derive(Debug, Serialize, Deserialize)]
struct Memory { id:i64, kind:String, title:String, body:String, tags:Vec<String>, event_at:Option<String>, key:Option<String>, created_at:String, updated_at:String }
#[derive(Serialize)]
struct Edge { from_id:i64, to_id:i64, label:String }
#[derive(Serialize)]
struct HistoryRow { id:i64, memory_id:i64, action:String, old_snapshot:serde_json::Value, ts:String }

/// Keyed or keyless insert; a NULL key never conflicts, so one statement serves both paths.
const INSERT_MEMORY:&str = "INSERT INTO memories(kind,title,body,tags,event_at,key) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(key) WHERE key IS NOT NULL DO NOTHING";

fn main() { if let Err(e)=run() { eprintln!("error: {e:#}"); process::exit(1); } }
fn run() -> Result<()> {
 let cli=Cli::parse();
 let path=cli.db.unwrap_or_else(|| env::var_os("RECALL_DB").map(PathBuf::from).unwrap_or_else(||PathBuf::from("recall.db")));
 if let Some(parent)=path.parent().filter(|p|!p.as_os_str().is_empty()) { fs::create_dir_all(parent)?; }
 let mut db=Connection::open(path)?; init(&db)?;
 match cli.command {
  Command::Add{kind,title,body,file,tags,date,key}=>{let body=read_body(body,file)?; let id=add_memory(&mut db,&kind,&title,&body,&tags,date.as_deref(),key.as_deref())?; println!("{id}")}
  Command::Get{id}=>{let m=memory(&db,id)?.context(format!("no memory with id {id}"))?; println!("{}",serde_json::to_string_pretty(&m)?);}
  Command::Update{id,kind,title,body,tags,date}=>{update_memory(&mut db,id,kind,title,body,tags,date)?; println!("updated {id}")}
  Command::Delete{id}=>{delete_memory(&mut db,id)?; println!("deleted {id}")}
  Command::History{id}=>{let rows=history(&db,id)?; println!("{}",serde_json::to_string_pretty(&rows)?);}
  Command::Search{query,limit}=>{let rows=search(&db,&query,limit)?; println!("{}",serde_json::to_string_pretty(&rows)?);}
  Command::Link{from,to,label}=>{for id in [from,to]{if memory(&db,id)?.is_none(){bail!("no memory with id {id}")}}; db.execute("INSERT INTO links(from_id,to_id,label) VALUES(?1,?2,?3) ON CONFLICT(from_id,to_id,label) DO NOTHING",params![from,to,label])?; println!("linked {from} -> {to}")}
  Command::Related{id}=>{if memory(&db,id)?.is_none(){bail!("no memory with id {id}")}; let mut s=db.prepare("SELECT from_id,to_id,label FROM links WHERE from_id=?1 OR to_id=?1 ORDER BY from_id,to_id,label")?; let rows=s.query_map([id],|r|Ok(Edge{from_id:r.get(0)?,to_id:r.get(1)?,label:r.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?; println!("{}",serde_json::to_string_pretty(&rows)?);}
  Command::Export{format,output}=>{let all=all_memories(&db)?; let mut s=db.prepare("SELECT from_id,to_id,label FROM links ORDER BY from_id,to_id,label")?; let edges=s.query_map([],|r|Ok(Edge{from_id:r.get(0)?,to_id:r.get(1)?,label:r.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?; let rendered=match format.as_str(){"json"=>serde_json::to_string_pretty(&serde_json::json!({"memories":all,"links":edges}))?,"markdown"|"md"=>markdown(&all,&edges),_=>bail!("format must be json or markdown")}; if let Some(p)=output{fs::write(p,rendered)?}else{println!("{rendered}")}}
  Command::Query{expression,limit,offset,sort,count_only}=>{match filter(&db,&expression,limit,offset,sort.as_deref(),count_only)?{Filtered::Count(n)=>println!("{n}"),Filtered::Rows(rows)=>println!("{}",serde_json::to_string_pretty(&rows)?)}}
  Command::Import{file}=>{let text=read_input(file)?; let (inserted,skipped)=import(&mut db,&text)?; println!("{}",serde_json::to_string_pretty(&serde_json::json!({"inserted":inserted,"skipped_duplicate_key":skipped}))?);}
  Command::Reindex=>{db.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES('rebuild')")?; let n:i64=db.query_row("SELECT COUNT(*) FROM memories",[],|r|r.get(0))?; println!("reindexed {n} memories")}
 }
 Ok(())
}
fn init(db:&Connection)->Result<()> {
 db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,tags TEXT NOT NULL DEFAULT '[]',event_at TEXT,key TEXT,created_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now')),updated_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now'))); CREATE TABLE IF NOT EXISTS memory_history(id INTEGER PRIMARY KEY,memory_id INTEGER NOT NULL,action TEXT NOT NULL,old_snapshot TEXT,ts TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now'))); CREATE TABLE IF NOT EXISTS links(from_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,to_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,label TEXT NOT NULL,PRIMARY KEY(from_id,to_id,label)); CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(title,kind,body,tags,content='memories',content_rowid='id'); CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memory_fts(rowid,title,kind,body,tags) VALUES(new.id,new.title,new.kind,new.body,new.tags); END; CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,title,kind,body,tags) VALUES('delete',old.id,old.title,old.kind,old.body,old.tags); END; CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,title,kind,body,tags) VALUES('delete',old.id,old.title,old.kind,old.body,old.tags); INSERT INTO memory_fts(rowid,title,kind,body,tags) VALUES(new.id,new.title,new.kind,new.body,new.tags); END;")?;
 ensure_column(db,"event_at")?;
 ensure_column(db,"key")?;
 db.execute("CREATE UNIQUE INDEX IF NOT EXISTS memories_key_uidx ON memories(key) WHERE key IS NOT NULL",[])?;
 Ok(())
}
/// Add a column to an existing `memories` table (no-op on fresh databases or after the first run).
fn ensure_column(db:&Connection,column:&str)->Result<()> {
 let exists:bool=db.query_row("SELECT COUNT(*)>0 FROM pragma_table_info('memories') WHERE name=?1",params![column],|r|r.get(0))?;
 if !exists{db.execute(&format!("ALTER TABLE memories ADD COLUMN {column} TEXT"),[])?;}
 Ok(())
}
fn read_body(body:Option<String>,file:Option<PathBuf>)->Result<String>{match(body,file){(Some(_),Some(_))=>bail!("choose either --body or --file"),(Some(b),None)=>Ok(b),(None,Some(p))=>fs::read_to_string(p).context("reading body file"),(None,None)=>bail!("provide --body or --file")}}
fn read_input(file:Option<PathBuf>)->Result<String>{match file{Some(p)=>fs::read_to_string(&p).with_context(||format!("reading {}",p.display())),None=>{let mut s=String::new(); io::stdin().read_to_string(&mut s).context("reading stdin")?; Ok(s)}}}
fn memory(db:&Connection,id:i64)->Result<Option<Memory>>{Ok(db.query_row("SELECT id,kind,title,body,tags,event_at,key,created_at,updated_at FROM memories WHERE id=?1",[id],|r|{let tags:String=r.get(4)?; Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,tags,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?))}).optional()?.map(|(id,kind,title,body,tags,event_at,key,created_at,updated_at)|Ok::<Memory,anyhow::Error>(Memory{id,kind,title,body,tags:serde_json::from_str(&tags)?,event_at,key,created_at,updated_at})).transpose()?)}
fn all_memories(db:&Connection)->Result<Vec<Memory>>{let mut s=db.prepare("SELECT id FROM memories ORDER BY id")?;let ids=s.query_map([],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;ids.into_iter().map(|id|memory(db,id)?.context("row disappeared")).collect()}
/// Insert a memory. When `key` is given and already exists, the existing id is returned
/// instead of inserting a duplicate; the check-and-insert runs in one IMMEDIATE transaction.
fn add_memory(db:&mut Connection,kind:&str,title:&str,body:&str,tags:&[String],date:Option<&str>,key:Option<&str>)->Result<i64>{
 let tags_json=serde_json::to_string(tags)?;
 match key{
  Some(k)=>{
   let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
   let n=tx.execute(INSERT_MEMORY,params![kind,title,body,tags_json,date,k])?;
   let id=if n>0{tx.last_insert_rowid()}else{tx.query_row("SELECT id FROM memories WHERE key=?1",params![k],|r|r.get(0))?};
   tx.commit()?;
   Ok(id)
  },
  None=>{db.execute(INSERT_MEMORY,params![kind,title,body,tags_json,date,Option::<&str>::None])?; Ok(db.last_insert_rowid())}
 }
}
/// Apply a partial update and append an audit row with the pre-change snapshot, atomically.
fn update_memory(db:&mut Connection,id:i64,kind:Option<String>,title:Option<String>,body:Option<String>,tags:Option<Vec<String>>,date:Option<String>)->Result<()> {
 if kind.is_none()&&title.is_none()&&body.is_none()&&tags.is_none()&&date.is_none(){bail!("provide at least one field to update")}
 let old=memory(&db,id)?.context(format!("no memory with id {id}"))?;
 let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
 tx.execute("INSERT INTO memory_history(memory_id,action,old_snapshot) VALUES(?1,'update',?2)",params![id,serde_json::to_string(&old)?])?;
 tx.execute("UPDATE memories SET kind=COALESCE(?1,kind),title=COALESCE(?2,title),body=COALESCE(?3,body),tags=COALESCE(?4,tags),event_at=COALESCE(?5,event_at),updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?6",params![kind,title,body,tags.map(|v|serde_json::to_string(&v)).transpose()?,date,id])?;
 tx.commit()?;
 Ok(())
}
/// Delete a memory (links cascade) and append an audit row holding the full record.
fn delete_memory(db:&mut Connection,id:i64)->Result<()> {
 let old=memory(&db,id)?.context(format!("no memory with id {id}"))?;
 let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
 tx.execute("INSERT INTO memory_history(memory_id,action,old_snapshot) VALUES(?1,'delete',?2)",params![id,serde_json::to_string(&old)?])?;
 tx.execute("DELETE FROM memories WHERE id=?1",[id])?;
 tx.commit()?;
 Ok(())
}
/// Append-only audit rows for a memory id, oldest first. Has no foreign key, so history
/// of deleted records remains readable by id.
fn history(db:&Connection,id:i64)->Result<Vec<HistoryRow>>{
 let mut s=db.prepare("SELECT id,memory_id,action,old_snapshot,ts FROM memory_history WHERE memory_id=?1 ORDER BY id")?;
 let rows=s.query_map([id],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
 rows.into_iter().map(|(id,memory_id,action,snapshot,ts)|Ok(HistoryRow{id,memory_id,action,old_snapshot:serde_json::from_str(&snapshot)?,ts})).collect()
}
/// FTS5 search; if the query does not parse as FTS5 syntax, retry it as a quoted literal phrase.
fn search(db:&Connection,q:&str,limit:usize)->Result<Vec<Memory>>{
 match fts_query(db,q,limit){
  Ok(rows)=>Ok(rows),
  Err(e)=>{let literal=format!("\"{}\"",q.replace('"',"\"\"")); match fts_query(db,&literal,limit){Ok(rows)=>Ok(rows),Err(e2)=>bail!("query is not valid FTS5 ({e:#}); the literal phrase retry failed too ({e2:#})")}}
 }
}
fn fts_query(db:&Connection,q:&str,limit:usize)->Result<Vec<Memory>>{let mut s=db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1 ORDER BY rank LIMIT ?2")?;let ids=s.query_map(params![q,limit as i64],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;ids.into_iter().map(|id|memory(db,id)?.context("index points to missing memory")).collect()}
enum Filtered{Count(usize),Rows(Vec<Memory>)}
/// Map a whitelisted sort spec to an ORDER BY clause (prevents SQL injection).
fn sort_sql(s:&str)->Result<String>{
 let (field,dir)=match s.split_once(':'){Some((f,d))=>(f.trim(),d.trim().to_ascii_lowercase()),None=>(s.trim(),"asc".to_string())};
 let field=match field{"id"|"created_at"|"updated_at"|"title"|"kind"|"event_at"=>field,_=>bail!("sortable fields: id, created_at, updated_at, title, kind, event_at (optionally :asc or :desc)")};
 let dir=match dir.as_str(){"asc"|"desc"=>dir,_=>bail!("sort direction must be asc or desc")};
 Ok(format!("{field} {dir}"))
}
/// Split a filter expression into (field, operator, value) at the leftmost operator token, so
/// phrases may contain later operator characters. Operators match longest-first at one position:
/// >=, <=, >, <, ~, =.
fn split_filter(e:&str)->Result<(&str,&str,&str)>{
 let mut best:Option<(usize,&'static str)>=None;
 for op in [">=","<=",">","<","~","="]{
  if let Some(pos)=e.find(op){
   let take=match best{Some((bp,bop))=>pos<bp||(pos==bp&&op.len()>bop.len()),None=>true};
   if take{best=Some((pos,op));}
  }
 }
 let (pos,op)=best.context("expected field=value, field~phrase, or event_at with >=, <=, >, or <")?;
 let field=e[..pos].trim();
 if field.is_empty(){bail!("expected field=value, field~phrase, or event_at with >=, <=, >, or <");}
 Ok((field,op,e[pos+op.len()..].trim()))
}
fn filter(db:&Connection,e:&str,limit:usize,offset:usize,sort:Option<&str>,count_only:bool)->Result<Filtered>{
 let (field,op,value)=split_filter(e)?;
 let pred=match(field,op){
  ("kind","=")=>"kind=?1",
  ("key","=")=>"key=?1",
  ("tag","=")=>"EXISTS(SELECT 1 FROM json_each(memories.tags) WHERE value=?1)",
  ("title","~")=>"title LIKE '%'||?1||'%'",
  ("body","~")=>"body LIKE '%'||?1||'%'",
  ("event_at",">=")=>"event_at>=?1",
  ("event_at","<=")=>"event_at<=?1",
  ("event_at",">")=>"event_at>?1",
  ("event_at","<")=>"event_at<?1",
  _=>bail!("supported filters: kind=value, key=value, tag=value, title~phrase, body~phrase, and event_at with >=, <=, >, or < (ISO 8601 dates compare lexicographically)")};
 if count_only{
  let n:i64=db.query_row(&format!("SELECT COUNT(*) FROM memories WHERE {pred}"),params![value],|r|r.get(0))?;
  return Ok(Filtered::Count(n as usize));
 }
 let order=match sort{Some(s)=>sort_sql(s)?,None=>"id ASC".to_string()};
 let sql=format!("SELECT id FROM memories WHERE {pred} ORDER BY {order} LIMIT ?2 OFFSET ?3");
 let mut s=db.prepare(&sql)?;
 let ids=s.query_map(params![value,limit as i64,offset as i64],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
 let rows=ids.into_iter().map(|id|memory(db,id)?.context("row disappeared")).collect::<Result<Vec<_>>>()?;
 Ok(Filtered::Rows(rows))
}
#[derive(Deserialize)]
struct ImportRow { kind:String, title:String, #[serde(default)] body:Option<String>, #[serde(default)] tags:Option<TagsInput>, #[serde(default)] date:Option<String>, #[serde(default)] key:Option<String> }
#[derive(Deserialize)]
#[serde(untagged)]
enum TagsInput{List(Vec<String>),Text(String)}
impl TagsInput{fn into_vec(self)->Vec<String>{match self{TagsInput::List(v)=>v,TagsInput::Text(s)=>s.split(',').map(|t|t.trim()).filter(|t|!t.is_empty()).map(String::from).collect()}}}
/// Import JSONL records in one transaction: a malformed line aborts the whole import (nothing
/// is committed), so a corrected re-run cannot duplicate unkeyed rows. Rows whose `key` exists
/// in the database or earlier in the file are skipped.
fn import(db:&mut Connection,text:&str)->Result<(usize,usize)>{
 let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
 let mut inserted=0usize; let mut skipped=0usize; let mut seen:HashSet<String>=HashSet::new();
 for (i,line) in text.lines().enumerate(){
  let line=line.trim(); if line.is_empty(){continue}
  let row:ImportRow=serde_json::from_str(line).with_context(||format!("line {} is not valid JSON",i+1))?;
  let tags=row.tags.map(|t|t.into_vec()).unwrap_or_default();
  if let Some(k)=row.key.as_deref(){ if !seen.insert(k.to_string()){skipped+=1;continue} }
  let n=tx.execute(INSERT_MEMORY,params![row.kind,row.title,row.body.unwrap_or_default(),serde_json::to_string(&tags)?,row.date,row.key])?;
  if n>0{inserted+=1}else{skipped+=1}
 }
 tx.commit()?;
 Ok((inserted,skipped))
}
fn markdown(ms:&[Memory],es:&[Edge])->String{let mut out=String::from("# Recall export\n\n");for m in ms{out+=&format!("## [{}] {}\n\n**Kind:** {}  \n**Tags:** {}  \n",m.id,m.title,m.kind,if m.tags.is_empty(){"—".into()}else{m.tags.join(", ")});if let Some(d)=m.event_at.as_deref(){out+=&format!("**Event date:** {d}  \n")}out+=&format!("**Updated:** {}\n\n{}\n\n",m.updated_at,m.body)}out.push_str("## Links\n\n");if es.is_empty(){out.push_str("No links.\n")}else{for e in es{out+=&format!("- {} —{}→ {}\n",e.from_id,e.label,e.to_id)}}out}

#[cfg(test)] mod tests{
use super::*;
fn mem(db:&Connection,id:i64)->Memory{memory(db,id).unwrap().unwrap()}
#[test]fn add_search_update_and_export(){let db=Connection::open_in_memory().unwrap();init(&db).unwrap();db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','Rust storage','SQLite local memory','[\"rust\"]')",[]).unwrap();assert_eq!(search(&db,"SQLite",10).unwrap().len(),1);db.execute("UPDATE memories SET title='New title' WHERE id=1",[]).unwrap();assert_eq!(search(&db,"New",10).unwrap()[0].title,"New title");assert!(markdown(&all_memories(&db).unwrap(),&[]).contains("New title"));}
#[test]fn search_falls_back_to_literal_phrase(){
 let db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','Weird','the phrase rust AND causes trouble','[]')",[]).unwrap();
 db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','Quotes','they say \"hi\" often','[]')",[]).unwrap();
 // 'rust AND' is invalid FTS5 (dangling operator) but must still match as a literal phrase
 assert_eq!(search(&db,"rust AND",10).unwrap().len(),1);
 // unbalanced double quote is invalid FTS5; retry as literal finds the record
 assert_eq!(search(&db,"say \"hi",10).unwrap().len(),1);
 // valid FTS5 queries keep working unchanged
 assert_eq!(search(&db,"trouble",10).unwrap().len(),1);
 assert_eq!(search(&db,"rust OR causes",10).unwrap().len(),1);
}
#[test]fn key_dedup_returns_existing_id(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 let id1=add_memory(&mut db,"note","first","b",&[],None,Some("k1")).unwrap();
 let id2=add_memory(&mut db,"note","first changed","b2",&[],None,Some("k1")).unwrap();
 assert_eq!(id1,id2);
 assert_eq!(mem(&db,id1).title,"first"); // existing record untouched
 let id3=add_memory(&mut db,"note","other","b",&[],None,Some("k2")).unwrap();
 assert_ne!(id1,id3);
 let id4=add_memory(&mut db,"note","nokey","b",&[],None,None).unwrap();
 let id5=add_memory(&mut db,"note","nokey","b",&[],None,None).unwrap();
 assert_ne!(id4,id5); // keyless rows never dedup
 assert_eq!(mem(&db,id3).key.as_deref(),Some("k2"));
}
#[test]fn date_field_roundtrips_and_updates(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 let id=add_memory(&mut db,"note","dated","b",&[],Some("2026-01-02T03:04:05Z"),None).unwrap();
 assert_eq!(mem(&db,id).event_at.as_deref(),Some("2026-01-02T03:04:05Z"));
 update_memory(&mut db,id,None,None,None,None,Some("2026-02-02T03:04:05Z".into())).unwrap();
 assert_eq!(mem(&db,id).event_at.as_deref(),Some("2026-02-02T03:04:05Z"));
 let md=markdown(&all_memories(&db).unwrap(),&[]);
 assert!(md.contains("**Event date:** 2026-02-02T03:04:05Z"));
 let id2=add_memory(&mut db,"note","undated","b",&[],None,None).unwrap();
 let md2=markdown(&[mem(&db,id2)],&[]);
 assert!(!md2.contains("Event date"));
}
#[test]fn history_captures_updates_and_deletes(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 let id=add_memory(&mut db,"note","orig","body",&[],None,None).unwrap();
 assert!(update_memory(&mut db,id,None,None,None,None,None).is_err()); // no fields -> error, no history row
 assert!(history(&db,id).unwrap().is_empty());
 update_memory(&mut db,id,Some("note".into()),Some("changed".into()),None,None,None).unwrap();
 let h=history(&db,id).unwrap();
 assert_eq!(h.len(),1); assert_eq!(h[0].action,"update");
 assert_eq!(h[0].old_snapshot["title"],"orig");
 delete_memory(&mut db,id).unwrap();
 let h=history(&db,id).unwrap();
 assert_eq!(h.len(),2); assert_eq!(h[1].action,"delete");
 assert_eq!(h[1].old_snapshot["title"],"changed");
 assert!(memory(&db,id).unwrap().is_none()); // history survives the deleted row
 assert!(delete_memory(&mut db,id).is_err());    // deleting twice errors, adds no second row
 assert_eq!(history(&db,id).unwrap().len(),2);
}
#[test]fn import_inserts_and_skips_duplicate_keys(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 let jsonl="{\"kind\":\"note\",\"title\":\"a\",\"body\":\"A\",\"tags\":[\"x\"],\"date\":\"2026-12-01T00:00:00Z\",\"key\":\"k1\"}\n{\"kind\":\"note\",\"title\":\"b\",\"body\":\"B\",\"key\":\"k2\"}\n{\"kind\":\"note\",\"title\":\"c\",\"body\":\"C\"}\n";
 assert_eq!(import(&mut db,jsonl).unwrap(),(3,0));
 // re-import: keyed rows are skipped, the unkeyed row is inserted again
 assert_eq!(import(&mut db,jsonl).unwrap(),(1,2));
 // duplicate keys within one batch are skipped too
 assert_eq!(import(&mut db,"{\"kind\":\"note\",\"title\":\"d\",\"key\":\"k3\"}\n{\"kind\":\"note\",\"title\":\"d2\",\"key\":\"k3\"}\n").unwrap(),(1,1));
 // tags accept a comma-separated string as well as an array
 import(&mut db,"{\"kind\":\"note\",\"title\":\"e\",\"tags\":\"p, q\"}\n").unwrap();
 let all=all_memories(&db).unwrap();
 let a=all.iter().find(|m|m.title=="a").unwrap();
 assert_eq!(a.event_at.as_deref(),Some("2026-12-01T00:00:00Z")); assert_eq!(a.tags,['x'.to_string()]);
 let e=all.iter().find(|m|m.title=="e").unwrap();
 assert_eq!(e.tags.len(),2); assert_eq!(e.tags[1],"q");
}
#[test]fn import_is_atomic_on_bad_lines(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 assert!(import(&mut db,"{\"kind\":\"note\",\"title\":\"f\"}\nnot json\n").is_err());
 assert!(!all_memories(&db).unwrap().iter().any(|m|m.title=="f")); // nothing committed
 assert!(import(&mut db,"{\"title\":\"missing kind\"}\n").is_err());
 assert!(all_memories(&db).unwrap().is_empty());
 assert_eq!(import(&mut db,"").unwrap(),(0,0)); // empty input is fine
}
#[test]fn query_count_sort_and_offset(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 for t in ["alpha","beta","gamma"]{add_memory(&mut db,"note",t,"b",&[],None,None).unwrap();}
 add_memory(&mut db,"task","todo","b",&[],None,None).unwrap();
 match filter(&db,"kind=note",100,0,None,true).unwrap(){Filtered::Count(n)=>assert_eq!(n,3),_=>panic!()}
 match filter(&db,"kind=note",2,1,Some("title:desc"),false).unwrap(){Filtered::Rows(r)=>{assert_eq!(r.len(),2);assert_eq!(r[0].title,"beta");assert_eq!(r[1].title,"alpha")},_=>panic!()}
 match filter(&db,"key=nope",10,0,None,false).unwrap(){Filtered::Rows(r)=>assert!(r.is_empty()),_=>panic!()}
 // count-only ignores limit/offset: it reports the full funnel count
 match filter(&db,"kind=note",1,0,None,true).unwrap(){Filtered::Count(n)=>assert_eq!(n,3),_=>panic!()}
 assert!(sort_sql("id; DROP TABLE memories").is_err());
 assert!(sort_sql("id:sideways").is_err());
 assert_eq!(sort_sql("event_at:desc").unwrap(),"event_at desc");
}
#[test]fn event_at_range_filter(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 add_memory(&mut db,"note","jan","b",&[],Some("2026-01-15T00:00:00Z"),None).unwrap();
 add_memory(&mut db,"note","mar","b",&[],Some("2026-03-15T00:00:00Z"),None).unwrap();
 add_memory(&mut db,"note","dec","b",&[],Some("2026-12-15T00:00:00Z"),None).unwrap();
 add_memory(&mut db,"note","undated","b",&[],None,None).unwrap(); // no event_at
 let titles=|r:Filtered|->Vec<String>{match r{Filtered::Rows(v)=>v.into_iter().map(|m|m.title).collect(),_=>panic!()}};
 assert_eq!(titles(filter(&db,"event_at>=2026-03-15",10,0,None,false).unwrap()),["mar","dec"]); // a date-only lower bound includes that day
 assert_eq!(titles(filter(&db,"event_at<=2026-03-15T00:00:00Z",10,0,None,false).unwrap()),["jan","mar"]); // full-timestamp upper bound is inclusive
 // a date-only upper bound sorts before that day's timestamps, so it excludes the boundary day;
 // to include a whole day use `<` with the next day (or a full timestamp)
 assert_eq!(titles(filter(&db,"event_at<=2026-03-15",10,0,None,false).unwrap()),["jan"]);
 // full-timestamp strict bounds exclude the boundary record exactly
 assert_eq!(titles(filter(&db,"event_at<2026-03-15T00:00:00Z",10,0,None,false).unwrap()),["jan"]);
 assert_eq!(titles(filter(&db,"event_at>2026-03-15T00:00:00Z",10,0,None,false).unwrap()),["dec"]);
 // records with no event_at never match a range
 let dated=titles(filter(&db,"event_at>=0000-00-00",10,0,None,false).unwrap());
 assert_eq!(dated.len(),3);assert!(!dated.contains(&"undated".to_string()));
 // ranges compose with --count-only and --sort
 match filter(&db,"event_at>=2026-01-01",10,0,None,true).unwrap(){Filtered::Count(n)=>assert_eq!(n,3),_=>panic!()}
 assert_eq!(titles(filter(&db,"event_at>=2026-01-01",10,0,Some("event_at:desc"),false).unwrap()),["dec","mar","jan"]);
}
#[test]fn split_filter_uses_leftmost_operator(){
 assert_eq!(split_filter("kind=note").unwrap(),("kind","=","note"));
 assert_eq!(split_filter("title~a=b").unwrap(),("title","~","a=b"));   // phrase keeps a later =
 assert_eq!(split_filter("title~x>=y").unwrap(),("title","~","x>=y")); // phrase keeps a later >=
 assert_eq!(split_filter("event_at>=2026-01-01").unwrap(),("event_at",">=","2026-01-01"));
 assert_eq!(split_filter("event_at<=2026-12-31").unwrap(),("event_at","<=","2026-12-31"));
 assert_eq!(split_filter("event_at>2026-01-01").unwrap(),("event_at",">","2026-01-01"));
 assert_eq!(split_filter("event_at<2026-01-01").unwrap(),("event_at","<","2026-01-01"));
 assert!(split_filter("nooperator").is_err());
 assert!(split_filter("=orphan").is_err()); // empty field name
 // comparison operators are only valid on event_at
 assert!(filter(&Connection::open_in_memory().unwrap(),"title>=x",1,0,None,false).is_err());
}
#[test]fn init_creates_links_table_with_cascade(){
 let db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','a','b','[]')",[]).unwrap();
 db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','c','b','[]')",[]).unwrap();
 db.execute("INSERT INTO links(from_id,to_id,label) VALUES(1,2,'motivates')",[]).unwrap();
 assert_eq!(db.query_row("SELECT COUNT(*) FROM links",[],|r|r.get::<_,i64>(0)).unwrap(),1);
 db.execute("DELETE FROM memories WHERE id=1",[]).unwrap();
 assert_eq!(db.query_row("SELECT COUNT(*) FROM links",[],|r|r.get::<_,i64>(0)).unwrap(),0); // cascade
}
#[test]fn reindex_recovers_from_index_drift(){
 let mut db=Connection::open_in_memory().unwrap();init(&db).unwrap();
 add_memory(&mut db,"note","findable","body text",&[],None,None).unwrap();
 db.execute("DROP TRIGGER memories_ai",[]).unwrap();
 add_memory(&mut db,"note","orphan","body text",&[],None,None).unwrap(); // in memories, missing from FTS
 assert!(search(&db,"orphan",10).unwrap().is_empty());
 db.execute("INSERT INTO memory_fts(memory_fts) VALUES('rebuild')",[]).unwrap();
 assert_eq!(search(&db,"orphan",10).unwrap().len(),1);
 assert_eq!(search(&db,"findable",10).unwrap().len(),1);
}
#[test]fn migrates_databases_from_before_key_and_date(){
 let mut db=Connection::open_in_memory().unwrap();
 // exact pre-change schema: no event_at/key columns, no history table, no key index
 db.execute_batch("CREATE TABLE memories(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,tags TEXT NOT NULL DEFAULT '[]',created_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now')),updated_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now'))); CREATE VIRTUAL TABLE memory_fts USING fts5(title,kind,body,tags,content='memories',content_rowid='id'); CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memory_fts(rowid,title,kind,body,tags) VALUES(new.id,new.title,new.kind,new.body,new.tags); END;").unwrap();
 db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','legacy','old record','[]')",[]).unwrap();
 init(&db).unwrap();
 assert_eq!(mem(&db,1).title,"legacy");
 assert!(mem(&db,1).event_at.is_none()&&mem(&db,1).key.is_none());
 let id=add_memory(&mut db,"note","new","b",&[],Some("2026-03-01T00:00:00Z"),Some("k1")).unwrap();
 assert_eq!(add_memory(&mut db,"note","new","b",&[],None,Some("k1")).unwrap(),id); // key index works post-migration
 assert_eq!(search(&db,"legacy",10).unwrap().len(),1); // FTS index intact
 update_memory(&mut db,id,None,Some("renamed".into()),None,None,None).unwrap();
 assert_eq!(history(&db,id).unwrap().len(),1);
}
}