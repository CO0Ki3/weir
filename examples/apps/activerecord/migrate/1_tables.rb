class Tables < ActiveRecord::Migration[8.0]
  def change
    create_table :users do |t|
      t.string :email, limit: 100, null: false, index: { unique: true }
    end
    create_table :orders do |t|
      t.references :user, null: false, foreign_key: true, index: false
      t.string :status, limit: 20, null: false
      t.column :created_at, connection.adapter_name == "PostgreSQL" ? :timestamptz : :datetime, null: false
      t.index [:user_id, :created_at], name: "idx_user_created"
    end
  end
end
