<?php

use Illuminate\Database\Capsule\Manager as Capsule;
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;

return new class extends Migration {
    public function up(): void
    {
        Capsule::schema()->table('orders', function (Blueprint $table) {
            $table->index('user_id', 'idx_user');
            $table->dropIndex('idx_user_created');
        });
    }
};
