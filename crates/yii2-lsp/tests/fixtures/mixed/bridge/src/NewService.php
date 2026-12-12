<?php
namespace bridge;

use Yii;

class NewService extends \yii\base\Component
{
    public function x() { return Yii::$app->id; }
}
