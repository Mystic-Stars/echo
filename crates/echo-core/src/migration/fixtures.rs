//! 从公开的导出字段构造，不含真实用户记录。
pub(super) const KEYS: &str = r#"{
  "scope":"currentDevice","version":1,"exportedAt":"2025-01-05T10:00:00Z",
  "currentStats":{"date":"2025-01-05T00:00:00","keyPresses":130,"keyPressCounts":{"Ctrl+C":100,"A":23,"LCtrl":4,"Unsupported":3},"sideBackClicks":7,"rightClicks":19,"mouseDistance":55.2,"scrollDistance":32,"appStats":{"Code":{"appName":"Code","displayName":"VS Code","keyPresses":90}}},
  "history":{"2025-01-05":{"date":"2025-01-05T00:00:00","keyPresses":130},"2025-01-04":{"keyPresses":200,"leftClicks":12}}
}"#;
pub(super) const MAC: &str = r#"{
  "version":1,"scope":"currentDevice",
  "history":{"2025-01-01":{"date":"2024-12-31T16:00:00Z","keyPresses":9,"leftClicks":2}},
  "currentStats":{"date":"2024-12-31T16:00:00Z","keyPresses":9,"leftClicks":2},
  "hourlyStats":{"timeZoneIdentifier":"Asia/Shanghai","buckets":{"1735660800":{"keys":9,"clicks":2}}}
}"#;
pub(super) const TAI:&str="CREATE TABLE AppModels(ID INTEGER,Name TEXT,File TEXT,CategoryID INTEGER,Alias TEXT);
CREATE TABLE CategoryModels(ID INTEGER,Name TEXT);
INSERT INTO CategoryModels VALUES (2,'开发');
INSERT INTO AppModels VALUES (1,'Code','C:\x5cApps\x5cCode.exe',2,'编辑器'),(2,'Other','',0,'');
CREATE TABLE DailyLogModels(Date TEXT,AppModelID INTEGER,Time INTEGER);
CREATE TABLE HoursLogModels(DataTime TEXT,AppModelID INTEGER,Time INTEGER);
INSERT INTO DailyLogModels VALUES ('2025-01-05 00:00:00',1,3600),('2025-01-05',2,840);
INSERT INTO HoursLogModels VALUES ('2025-01-05 10:00:00',1,1800),('2025-01-05 11:00:00',1,1800),('2025-01-05 11:00:00',2,240);
CREATE TABLE WebBrowseLogModels(Title TEXT); INSERT INTO WebBrowseLogModels VALUES ('private-web-title');";
