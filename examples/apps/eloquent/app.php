<?php
// Stands in for the test suite of an application. Usage: php app.php url base|branch

require __DIR__ . '/vendor/autoload.php';

use Illuminate\Database\Capsule\Manager as Capsule;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Migrations\DatabaseMigrationRepository;
use Illuminate\Database\Migrations\Migrator;
use Illuminate\Filesystem\Filesystem;

[, $url, $side] = $argv;
$parts = parse_url($url);
$capsule = new Capsule;
$capsule->addConnection([
    'driver' => $parts['scheme'] === 'mysql' ? 'mysql' : 'pgsql', 'host' => $parts['host'], 'port' => $parts['port'],
    'database' => ltrim($parts['path'], '/'), 'username' => $parts['user'], 'charset' => 'utf8',
]);
$capsule->setAsGlobal();
$capsule->bootEloquent();

$resolver = $capsule->getDatabaseManager();
$repository = new DatabaseMigrationRepository($resolver, 'migrations');
$repository->createRepository();
$migrator = new Migrator($repository, $resolver, new Filesystem);
$migrator->run([__DIR__ . '/migrations/base', ...($side === 'branch' ? [__DIR__ . '/migrations/branch'] : [])]);

class User extends Model
{
    public $timestamps = false;
    protected $guarded = [];

    public function orders()
    {
        return $this->hasMany(Order::class);
    }
}

class Order extends Model
{
    public $timestamps = false;
    protected $guarded = [];

    public function user()
    {
        return $this->belongsTo(User::class);
    }
}

$email = 'a@example.com';
$user = User::create(['email' => $email]);
User::upsert([['email' => $email]], ['email'], ['email']);
$order = ['user_id' => $user->id, 'status' => 'PAID', 'created_at' => date('Y-m-d H:i:s')];
Order::insert([$order, $order]);
User::where('email', $email)->firstOrFail();
Order::where('user_id', $user->id)->orderByDesc('created_at')->limit(20)->get();
User::with('orders')->where('id', $user->id)->get();
Order::whereHas('user', fn ($q) => $q->where('email', $email))->where('status', 'PAID')->get();
Order::whereIn('id', [1, 2, 3])->get();
Order::where('user_id', $user->id)->exists();
Order::findOrFail(1)->update(['status' => 'SHIPPED']);
Order::findOrFail(2)->delete();
if ($side === 'branch') {
    Order::where('status', 'like', '%AI%')->count();
}
