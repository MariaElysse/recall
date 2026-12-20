use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{env, fs, path::{Path, PathBuf}, process};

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
    Add { #[arg(long)] kind: String, #[arg(long)] title: String, #[arg(long)] body: Option<String>, #[arg(long)] file: Option<PathBuf>, #[arg(long, value_delimiter=',')] tags: Vec<String> },
    /// Show one memory by id
    Get { id: i64 },
    /// Replace a memory's title, kind, body, or tags (only supplied fields change)
    Update { id: i64, #[arg(long)] kind: Option<String>, #[arg(long)] title: Option<String>, #[arg(long)] body: Option<String>, #[arg(long, value_delimiter=',')] tags: Option<Vec<String>> },
    /// Permanently remove a memory and its links
    Delete { id: i64 },
    /// Full-text search across titles, kinds, bodies, and tags
    Search { query: String, #[arg(long, default_value_t=20)] limit: usize },
    /// Create a directed, labeled relation from one memory to another
    Link { from: i64, to: i64, #[arg(long, default_value="related")] label: String },
    /// List links for a memory
    Related { id: i64 },
    /// Export all memories and links as JSON or readable Markdown
    Export { #[arg(long, default_value="json")] format: String, #[arg(long)] output: Option<PathBuf> },
    /// Filter/query records using a small SQL-like expression: kind=note, tag=rust, or title~phrase
    Query { expression: String, #[arg(long, default_value_t=100)] limit: usize },
}
#[derive(Debug, Serialize, Deserialize)]
struct Memory { id:i64, kind:String, title:String, body:String, tags:Vec<String>, created_at:String, updated_at:String }
#[derive(Serialize)]
struct Edge { from_id:i64, to_id:i64, label:String }
fn main() { if let Err(e)=run() { eprintln!("error: {e:#}"); process::exit(1); } }
fn run() -> Result<()> {
 let cli=Cli::parse(); let path=cli.db.unwrap_or_else(|| env::var_os("RECALL_DB").map(PathBuf::from).unwrap_or_else(||PathBuf::from("recall.db")));
 if let Some(parent)=path.parent().filter(|p|!p.as_os_str().is_empty()) { fs::create_dir_all(parent)?; }
 let db=Connection::open(path)?; init(&db)?;
 match cli.command {
  Command::Add{kind,title,body,file,tags}=>{ let body=read_body(body,file)?; db.execute("INSERT INTO memories(kind,title,body,tags) VALUES(?1,?2,?3,?4)",params![kind,title,body,serde_json::to_string(&tags)?])?; let id=db.last_insert_rowid(); println!("{id}"); }
  Command::Get{id}=>{let m=memory(&db,id)?.context(format!("no memory with id {id}"))?; println!("{}",serde_json::to_string_pretty(&m)?);}
  Command::Update{id,kind,title,body,tags}=>{ if kind.is_none()&&title.is_none()&&body.is_none()&&tags.is_none(){bail!("provide at least one field to update")}; let exists=memory(&db,id)?.is_some(); if !exists{bail!("no memory with id {id}")};
   db.execute("UPDATE memories SET kind=COALESCE(?1,kind),title=COALESCE(?2,title),body=COALESCE(?3,body),tags=COALESCE(?4,tags),updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?5",params![kind,title,body,tags.map(|v|serde_json::to_string(&v)).transpose()?,id])?; println!("updated {id}"); }
  Command::Delete{id}=>{let n=db.execute("DELETE FROM memories WHERE id=?1",[id])?; if n==0{bail!("no memory with id {id}")}; println!("deleted {id}");}
  Command::Search{query,limit}=>{let rows=search(&db,&query,limit)?; println!("{}",serde_json::to_string_pretty(&rows)?);}
  Command::Link{from,to,label}=>{for id in [from,to]{if memory(&db,id)?.is_none(){bail!("no memory with id {id}")}}; db.execute("INSERT INTO links(from_id,to_id,label) VALUES(?1,?2,?3) ON CONFLICT(from_id,to_id,label) DO NOTHING",params![from,to,label])?; println!("linked {from} -> {to}");}
  Command::Related{id}=>{if memory(&db,id)?.is_none(){bail!("no memory with id {id}")}; let mut s=db.prepare("SELECT from_id,to_id,label FROM links WHERE from_id=?1 OR to_id=?1 ORDER BY from_id,to_id,label")?; let rows=s.query_map([id],|r|Ok(Edge{from_id:r.get(0)?,to_id:r.get(1)?,label:r.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?; println!("{}",serde_json::to_string_pretty(&rows)?);}
  Command::Export{format,output}=>{let all=all_memories(&db)?; let mut s=db.prepare("SELECT from_id,to_id,label FROM links ORDER BY from_id,to_id,label")?; let edges=s.query_map([],|r|Ok(Edge{from_id:r.get(0)?,to_id:r.get(1)?,label:r.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?; let rendered=match format.as_str(){"json"=>serde_json::to_string_pretty(&serde_json::json!({"memories":all,"links":edges}))?,"markdown"|"md"=>markdown(&all,&edges),_=>bail!("format must be json or markdown")}; if let Some(p)=output{fs::write(p,rendered)?}else{println!("{rendered}")}}
  Command::Query{expression,limit}=>{let rows=filter(&db,&expression,limit)?; println!("{}",serde_json::to_string_pretty(&rows)?);}
 }
 Ok(())
}
fn init(db:&Connection)->Result<()> { db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,tags TEXT NOT NULL DEFAULT '[]',created_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now')),updated_at TEXT NOT NULL DEFAULT(strftime('%Y-%m-%dT%H:%M:%fZ','now'))); CREATE TABLE IF NOT EXISTS links(from_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,to_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,label TEXT NOT NULL,PRIMARY KEY(from_id,to_id,label)); CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(title,kind,body,tags,content='memories',content_rowid='id'); CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memory_fts(rowid,title,kind,body,tags) VALUES(new.id,new.title,new.kind,new.body,new.tags); END; CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,title,kind,body,tags) VALUES('delete',old.id,old.title,old.kind,old.body,old.tags); END; CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,title,kind,body,tags) VALUES('delete',old.id,old.title,old.kind,old.body,old.tags); INSERT INTO memory_fts(rowid,title,kind,body,tags) VALUES(new.id,new.title,new.kind,new.body,new.tags); END;")?; Ok(()) }
fn read_body(body:Option<String>,file:Option<PathBuf>)->Result<String>{match(body,file){(Some(_),Some(_))=>bail!("choose either --body or --file"),(Some(b),None)=>Ok(b),(None,Some(p))=>fs::read_to_string(p).context("reading body file"),(None,None)=>bail!("provide --body or --file")}}
fn memory(db:&Connection,id:i64)->Result<Option<Memory>>{Ok(db.query_row("SELECT id,kind,title,body,tags,created_at,updated_at FROM memories WHERE id=?1",[id],|r|{let tags:String=r.get(4)?; Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,tags,r.get(5)?,r.get(6)?))}).optional()?.map(|(id,kind,title,body,tags,created_at,updated_at)|Ok::<Memory,anyhow::Error>(Memory{id,kind,title,body,tags:serde_json::from_str(&tags)?,created_at,updated_at})).transpose()?)}
fn all_memories(db:&Connection)->Result<Vec<Memory>>{let mut s=db.prepare("SELECT id FROM memories ORDER BY id")?;let ids=s.query_map([],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;ids.into_iter().map(|id|memory(db,id)?.context("row disappeared")).collect()}
fn search(db:&Connection,q:&str,limit:usize)->Result<Vec<Memory>>{let mut s=db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1 ORDER BY rank LIMIT ?2")?;let ids=s.query_map(params![q,limit as i64],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;ids.into_iter().map(|id|memory(db,id)?.context("index points to missing memory")).collect()}
fn filter(db:&Connection,e:&str,limit:usize)->Result<Vec<Memory>>{let (field,op,value)=if let Some((k,v))=e.split_once('~'){(k.trim(),"like",v.trim())}else if let Some((k,v))=e.split_once('='){(k.trim(),"eq",v.trim())}else{bail!("expected field=value or title~phrase")};let sql=match(field,op){("kind","eq")=>"SELECT id FROM memories WHERE kind=?1 ORDER BY id LIMIT ?2",("tag","eq")=>"SELECT id FROM memories WHERE EXISTS(SELECT 1 FROM json_each(memories.tags) WHERE value=?1) ORDER BY id LIMIT ?2",("title","like")=>"SELECT id FROM memories WHERE title LIKE '%'||?1||'%' ORDER BY id LIMIT ?2",("body","like")=>"SELECT id FROM memories WHERE body LIKE '%'||?1||'%' ORDER BY id LIMIT ?2",_=>bail!("supported filters: kind=value, tag=value, title~phrase, body~phrase")};let mut s=db.prepare(sql)?;let ids=s.query_map(params![value,limit as i64],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;ids.into_iter().map(|id|memory(db,id)?.context("row disappeared")).collect()}
fn markdown(ms:&[Memory],es:&[Edge])->String{let mut out=String::from("# Recall export\n\n");for m in ms{out+=&format!("## [{}] {}\n\n**Kind:** {}  \n**Tags:** {}  \n**Updated:** {}\n\n{}\n\n",m.id,m.title,m.kind,if m.tags.is_empty(){"—".into()}else{m.tags.join(", ")},m.updated_at,m.body)}out.push_str("## Links\n\n");if es.is_empty(){out.push_str("No links.\n")}else{for e in es{out+=&format!("- {} —{}→ {}\n",e.from_id,e.label,e.to_id)}}out}

#[cfg(test)] mod tests{use super::*;#[test]fn add_search_update_and_export(){let db=Connection::open_in_memory().unwrap();init(&db).unwrap();db.execute("INSERT INTO memories(kind,title,body,tags) VALUES('note','Rust storage','SQLite local memory','[\"rust\"]')",[]).unwrap();assert_eq!(search(&db,"SQLite",10).unwrap().len(),1);db.execute("UPDATE memories SET title='New title' WHERE id=1",[]).unwrap();assert_eq!(search(&db,"New",10).unwrap()[0].title,"New title");assert!(markdown(&all_memories(&db).unwrap(),&[]).contains("New title"));}}
