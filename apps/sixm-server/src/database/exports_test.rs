#[test]
fn imported_tables_use_declared_types_only_on_the_compatibility_api() {
    let tmp = Scratch::new();
    let engine = Engine::new(tmp.0.clone(), Settings::default());
    let vm = vm("imports");
    vm.set("SERVER", true).unwrap();
    let session = engine.bind(&vm).unwrap();
    vm.enable_fivem(&Default::default()).unwrap();
    vm.load("mysql", include_str!("../mysql.luau")).unwrap();
    vm.load_fivem("server.lua",r#"
MySQL.ready(function()
    local function run(sql,args)
        local answer,why=MySQL.query.await(sql,args)
        assert(answer,why)
        return answer
    end
    run([[
        CREATE TABLE IF NOT EXISTS `users` (
          `id` INT(11) UNSIGNED NOT NULL AUTO_INCREMENT,
          `name` VARCHAR(80) COLLATE='utf8mb4_general_ci' NOT NULL,
          `enabled` BOOLEAN NOT NULL DEFAULT 0,
          `joined` DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
          `settings` LONGTEXT NOT NULL CHECK (json_valid(`settings`)),
          PRIMARY KEY (`id`) USING BTREE,
          UNIQUE KEY `by_name` (`name`)
        ) ENGINE=InnoDB AUTO_INCREMENT=15 DEFAULT CHARSET='utf8mb4' ROW_FORMAT=DYNAMIC
    ]])
    run([[
        CREATE TABLE `vehicles` (
          `id` INTEGER NOT NULL AUTO_INCREMENT,
          `plate` VARCHAR(20) NOT NULL,
          `owner` VARCHAR(200) NOT NULL,
          `stored` TINYINT(1) NOT NULL DEFAULT 0,
          `seen` TIMESTAMP DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
          `state` TEXT CHECK (json_valid(`state`)),
          PRIMARY KEY (`id`) USING BTREE,
          KEY `by_owner` (`owner`(191)) USING BTREE,
          UNIQUE KEY `by_plate` (`plate`)
        ) ENGINE=InnoDB DEFAULT CHARSET='latin1' ROW_FORMAT=COMPACT
    ]])
    assert(MySQL.insert.await("INSERT INTO users SET name=?,enabled=?,joined=?,settings=?",{"abc",false,"1970-01-01 00:00:01.250","{}"})==15)
    local user=MySQL.single.await("SELECT enabled AS ok, joined, enabled+0 AS calculated FROM users")
    assert(user.ok==false and user.joined==1250 and user.calculated==0)
    assert(MySQL.scalar.await("SELECT enabled FROM users")==false)
    local raw=db.one.await("SELECT enabled, joined FROM users")
    assert(raw.enabled==0 and raw.joined=="1970-01-01 00:00:01.250")
    assert(MySQL.update.await("UPDATE users SET enabled=? WHERE name=? LIMIT 1",{true,"abc"})==1)
    assert(MySQL.scalar.await("SELECT enabled FROM users")==true)
    run("INSERT INTO users(name,settings) VALUES(?,?) ON DUPLICATE KEY UPDATE enabled=0",{"abc","{}"})
    assert(MySQL.scalar.await("SELECT enabled FROM users")==false)
    run("CREATE TABLE IF NOT EXISTS users(id INT PRIMARY KEY AUTO_INCREMENT) AUTO_INCREMENT=999")
    assert(MySQL.insert.await("INSERT INTO users(name,settings) VALUES(?,?)",{"xyz","{}"})<999)
    local sql="INSERT INTO vehicles(plate,owner,stored,seen,state) VALUES(?,?,?,?,?)"
    run(sql,{"A","abc",false,"1970-01-01 00:00:03","{}"})
    run(sql,{"B","abc",false,"1970-01-01 00:00:04","{}"})
    local vehicle=MySQL.single.await("SELECT stored,seen FROM vehicles WHERE plate='A'")
    assert(vehicle.stored==false and vehicle.seen==3000)
    local stock=db.one.await("SELECT stored,seen FROM vehicles WHERE plate='A'")
    assert(stock.stored==0 and stock.seen=="1970-01-01 00:00:03")
    assert(MySQL.update.await("UPDATE vehicles SET stored=? WHERE owner=? ORDER BY id DESC LIMIT 1",{true,"abc"})==1)
    assert(MySQL.scalar.await("SELECT stored FROM vehicles WHERE plate='B'")==true)
    run(sql.." ON DUPLICATE KEY UPDATE stored=VALUES(stored)",{"A","abc",true,"1970-01-01 00:00:01","{}"})
    assert(MySQL.scalar.await("SELECT stored FROM vehicles WHERE plate='A'")==true)
    run("ALTER TABLE vehicles ADD COLUMN IF NOT EXISTS stored TINYINT(1), ADD mileage INT DEFAULT 7")
    assert(MySQL.scalar.await("SELECT mileage FROM vehicles")==7)
    assert(not MySQL.query.await("ALTER TABLE vehicles ADD temp_value INT, ADD mileage INT"))
    assert(not MySQL.query.await("SELECT temp_value FROM vehicles"))
    assert(MySQL.update.await("DELETE FROM vehicles WHERE owner=? ORDER BY id LIMIT 1",{"abc"})==1)
    run("TRUNCATE TABLE VEHICLES")
    assert(MySQL.insert.await(sql,{"Z","xyz",false,"1970-01-01 00:00:01","{}"})==1)
    db.run("CREATE TABLE finished(id INTEGER)")
end)
"#).unwrap();
    session.activate();
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until {
        let errors = vm.tick();
        assert!(errors.is_empty(), "{errors:?}");
        session.pump_until(&vm, until).unwrap();
        if session.queue.borrow().is_empty()
            && matches!(
                read(
                    &engine,
                    "imports",
                    "SELECT count(*) FROM sqlite_master WHERE name='finished'"
                ),
                Ok(Answer::Scalar(Cell::Plain(SqlValue::Integer(1))))
            )
        {
            flush(&engine);
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("the ported resource did not finish")
}

#[test]
fn limited_changes_reject_shadowed_or_absent_rowids() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE shadow(rowid INTEGER, v INT); CREATE TABLE absent(k INTEGER PRIMARY KEY, v INT) WITHOUT ROWID; CREATE TABLE plain(v INT); CREATE VIEW projection AS SELECT * FROM plain;").unwrap();
    for name in ["shadow", "absent", "projection"] {
        assert!(check_rowid(&db, name).is_err(), "{name}");
    }
    check_rowid(&db, "plain").unwrap();
}
