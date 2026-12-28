// Stands in for the test suite of an application. Usage: go run . url base|branch
package main

import (
	"embed"
	"os"
	"strings"
	"time"

	"github.com/pressly/goose/v3"
	"gorm.io/driver/mysql"
	"gorm.io/driver/postgres"
	"gorm.io/gorm"
	"gorm.io/gorm/clause"
)

//go:embed base/*.sql branch/*.sql mysql/*/*.sql
var migrations embed.FS

type User struct {
	ID     int
	Email  string
	Orders []Order
}

type Order struct {
	ID        int
	UserID    int
	User      User
	Status    string
	CreatedAt time.Time
}

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	url, side := os.Args[1], os.Args[2]
	dialect, joined := "postgres", `"User"`
	open, folder := postgres.Open(url+"?sslmode=disable"), side
	if rest, found := strings.CutPrefix(url, "mysql://"); found {
		dialect, joined, folder = "mysql", "`User`", "mysql/"+side
		// root@127.0.0.1:3306/base
		rest = strings.Replace(rest, "@", "@tcp(", 1)
		open = mysql.Open(strings.Replace(rest, "/", ")/", 1) + "?parseTime=true")
	}
	db, err := gorm.Open(open, &gorm.Config{})
	check(err)
	conn, err := db.DB()
	check(err)
	goose.SetBaseFS(migrations)
	check(goose.SetDialect(dialect))
	check(goose.Up(conn, folder))

	email := "a@example.com"
	user := User{Email: email}
	check(db.Create(&user).Error)
	check(db.Clauses(clause.OnConflict{
		Columns:   []clause.Column{{Name: "email"}},
		DoUpdates: clause.AssignmentColumns([]string{"email"}),
	}).Create(&User{Email: email}).Error)
	now := time.Now()
	check(db.Create(&[]Order{
		{UserID: user.ID, Status: "PAID", CreatedAt: now},
		{UserID: user.ID, Status: "PAID", CreatedAt: now},
	}).Error)

	var users []User
	var orders []Order
	check(db.Where("email = ?", email).First(&User{}).Error)
	check(db.Where("user_id = ?", user.ID).Order("created_at desc").Limit(20).Find(&orders).Error)
	check(db.Preload("Orders").Find(&users, user.ID).Error)
	check(db.Joins("User").Where(joined+".email = ? AND status = ?", email, "PAID").Find(&orders).Error)
	check(db.Find(&orders, []int{1, 2, 3}).Error)
	check(db.Model(&Order{}).Where("id = ?", 1).Update("status", "SHIPPED").Error)
	check(db.Delete(&Order{}, 2).Error)
	if side == "branch" {
		var n int64
		check(db.Model(&Order{}).Where("status LIKE ?", "%AI%").Count(&n).Error)
	}
}
