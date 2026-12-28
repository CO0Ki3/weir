class ShortenIndex < ActiveRecord::Migration[8.0]
  def change
    add_index :orders, :user_id, name: "idx_user"
    remove_index :orders, name: "idx_user_created"
  end
end
