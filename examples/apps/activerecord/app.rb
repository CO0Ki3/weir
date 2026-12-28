# Stands in for the test suite of an application. Usage: ruby app.rb url base|branch
require "active_record"
require "erb"

url, side = ARGV
mysql = url.start_with?("mysql://")
url = url.sub("mysql://", "trilogy://")
# In Rails, these two settings do the same:
#   config.active_record.query_log_tags_enabled = true
#   config.active_record.query_log_tags = [:source_location]
ActiveRecord::QueryLogs.tags = [{ source_location: -> { caller_locations.find { |l| l.path == __FILE__ }&.then { |l| "#{File.basename(l.path)}:#{l.lineno}" } } }]
ActiveRecord::QueryLogs.tags_formatter = :sqlcommenter
ActiveRecord.query_transformers << ActiveRecord::QueryLogs
ActiveRecord.disable_prepared_statements = true
ActiveRecord::Base.establish_connection(url)
version = { "base" => 1, "branch" => 2 }.fetch(side)
ActiveRecord::Migration.verbose = false
ActiveRecord::MigrationContext.new(File.join(__dir__, "migrate")).up(version)

class User < ActiveRecord::Base
  has_many :orders
end

class Order < ActiveRecord::Base
  belongs_to :user
end

email = "a@example.com"
user = User.create!(email: email)
User.upsert({ email: email }, **(mysql ? {} : { unique_by: :email }))
Order.insert_all!([{ user_id: user.id, status: "PAID", created_at: Time.now }] * 2)
User.find_by!(email: email)
Order.where(user_id: user.id).order(created_at: :desc).limit(20).to_a
User.where(id: user.id).includes(:orders).to_a
Order.joins(:user).where(users: { email: email }, status: "PAID").to_a
Order.where(id: [1, 2, 3]).to_a
Order.exists?(user_id: user.id)
Order.find(1).update!(status: "SHIPPED")
Order.find(2).destroy!
Order.where("status LIKE ?", "%AI%").count if side == "branch"
