<?php
require __DIR__ . '/../vendor/autoload.php';
require __DIR__ . '/../src/Yii.php';

$config = require __DIR__ . '/../config/app.php';

$app = new acme\core\WebApplication($config);
$app->run();
