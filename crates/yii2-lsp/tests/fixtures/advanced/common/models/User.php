<?php
namespace common\models;

use Yii;
use yii\db\ActiveRecord;

class User extends ActiveRecord
{
    public function upload()
    {
        return Yii::$app->storage->save($this);
    }
}
